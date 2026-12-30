//! Per-request tenant resolvers — turn an incoming HTTP request into
//! an [`Org`] from the registry.
//!
//! The headline routing mode is **subdomain**:
//! `acme.app.com` → org with `host_pattern = "acme.app.com"`. Cookie
//! isolation by subdomain is the security win — tenant A's session
//! cookie is unreadable from tenant B's domain by browser policy.
//!
//! # Built-in resolvers
//!
//! | Resolver               | Matches against                 | Notes                                          |
//! |------------------------|---------------------------------|------------------------------------------------|
//! | [`SubdomainResolver`]  | `Org.host_pattern` ↔ `Host` hdr | Default — composed first in `ChainResolver::standard()`. |
//! | [`PathPrefixResolver`] | `Org.path_prefix` ↔ URL path    | Opt-in — caller adds explicitly.               |
//! | [`HeaderResolver`]     | `Org.slug` ↔ user header value  | API-only deployments.                          |
//! | [`PortResolver`]       | `Org.port` ↔ listener port      | Niche — hard-isolated tenant ports.            |
//! | [`ChainResolver`]      | tries each in order             | Operator builds the chain in `main.rs`.        |
//!
//! # `ChainResolver::standard()`
//!
//! `[Subdomain, RegisteredHost]`. Header and path-prefix are **not** in
//! it — the operator opts in explicitly when they need those modes.
//!
//! # Apex (no subdomain) handling
//!
//! Bare `app.com` does **not** resolve to any tenant: the resolver
//! returns `Ok(None)`, and the apex serves the operator console at its
//! root (`/`, `/login`, `/orgs`, ...) instead of a tenant.

use crate::core::Column as _;
use crate::sql::FetcherPool;
use crate::sql::Pool;
use async_trait::async_trait;
use http::request::Parts;
use http::HeaderName;

use super::error::TenancyError;
use super::resolver_cache::{Breaker, Cached, GenerationPoll, HostTtlCache};
use super::unresolved::TenantRegistry;
use crate::core::tenant::Org;
use crate::sql::PoolId;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

/// Resolve an HTTP request to an [`Org`] from the registry.
///
/// Built-ins live in this module; apps add their own (JWT claims, API
/// key prefixes, geo routing, etc.).
///
/// `Ok(None)` means "no tenant matched"; the caller decides whether
/// that's a 404 or a fallthrough (e.g. the apex hits the operator
/// UI without ever calling the resolver).
///
/// Keeps `#[async_trait]` because it is used as `dyn`: `ChainResolver` and the tenant admin hold `dyn OrgResolver`.
#[async_trait]
pub trait OrgResolver: Send + Sync + 'static {
    /// Resolve `parts` against `registry` to find the matching tenant.
    ///
    /// # Errors
    /// Returns [`TenancyError::Driver`] for SQL failures during the
    /// lookup, [`TenancyError::Validation`] for malformed registry
    /// rows, or [`TenancyError::Resolution`] for explicit "no
    /// tenant" with diagnostic context (rare — most no-match cases
    /// return `Ok(None)`).
    async fn resolve(&self, parts: &Parts, registry: &Pool) -> Result<Option<Org>, TenancyError>;

    /// [`Self::resolve`] against a [`TenantRegistry`]. The framework
    /// calls this one; the default passes `registry.pool()` on.
    ///
    /// # Errors
    /// As [`Self::resolve`].
    async fn resolve_in(
        &self,
        parts: &Parts,
        registry: &TenantRegistry,
    ) -> Result<Option<Org>, TenancyError> {
        self.resolve(parts, registry.pool()).await
    }

    /// [`Self::resolve_in`], sharing the org a resolver caches instead of
    /// copying it. The default wraps what `resolve_in` returns.
    ///
    /// # Errors
    /// As [`Self::resolve`].
    async fn resolve_shared_in(
        &self,
        parts: &Parts,
        registry: &TenantRegistry,
    ) -> Result<Option<Arc<Org>>, TenancyError> {
        Ok(self.resolve_in(parts, registry).await?.map(Arc::new))
    }

    /// Refuse this resolver at boot when it is unsafe on `tier` (the
    /// `RUSTANGO_ENV` value). `ChainResolver::push` and the tenant admin's
    /// `build` run it; a resolver that wraps another forwards it.
    ///
    /// # Errors
    /// [`TenancyError::OpenHeaderResolver`] for a [`HeaderResolver`] with
    /// no allow list on the prod tier.
    fn check_boot(&self, tier: &str) -> Result<(), TenancyError> {
        let _ = tier;
        Ok(())
    }
}

/// Panic when `resolver` is unsafe on this process's tier: the boot check
/// for builders that cannot return an error.
pub(crate) fn assert_boot_safe(resolver: &dyn OrgResolver, who: &str) {
    if let Err(e) = resolver.check_boot(&crate::env::tier_from_env()) {
        panic!("{who}: {e}");
    }
}

/// The owned answer for the public `resolve`: one copy, at the API boundary.
fn owned(found: Result<Option<Arc<Org>>, TenancyError>) -> Result<Option<Org>, TenancyError> {
    found.map(|o| o.map(Arc::unwrap_or_clone))
}

/// [`OrgResolver`] for a built-in resolver: `resolve` and
/// `resolve_shared_in`, both from its inherent `shared` lookup.
macro_rules! shared_resolver {
    ($t:ty $(, { $($extra:tt)* })?) => {
        #[async_trait]
        impl OrgResolver for $t {
            $($($extra)*)?

            async fn resolve(
                &self,
                parts: &Parts,
                registry: &Pool,
            ) -> Result<Option<Org>, TenancyError> {
                owned(self.shared(parts, registry).await)
            }

            async fn resolve_shared_in(
                &self,
                parts: &Parts,
                registry: &TenantRegistry,
            ) -> Result<Option<Arc<Org>>, TenancyError> {
                self.shared(parts, registry.pool()).await
            }
        }
    };
}

// ---------------- SubdomainResolver ----------------

/// Match the request's `Host` header against `Org.host_pattern`.
///
/// A request to `acme.app.com` finds the org whose `host_pattern` is
/// exactly `"acme.app.com"`. The apex (`app.com`) never matches —
/// only orgs with an explicit non-null `host_pattern` are eligible.
///
/// `apex_domain` is informational — used in error messages and as
/// part of the boot pre-flight check that warns when `apex_domain`
/// looks malformed. It does NOT auto-derive slugs from subdomains;
/// `cargo run -- create-tenant <slug>` writes the full `host_pattern`
/// to the Org row, and the resolver matches it verbatim.
#[non_exhaustive]
pub struct SubdomainResolver {
    pub apex_domain: String,
}

impl SubdomainResolver {
    /// Construct from the apex (e.g. `"app.example.com"`). The apex is
    /// not validated here.
    #[must_use]
    pub fn new(apex_domain: impl Into<String>) -> Self {
        Self {
            apex_domain: apex_domain.into(),
        }
    }
}

shared_resolver!(SubdomainResolver);

impl SubdomainResolver {
    async fn shared(
        &self,
        parts: &Parts,
        registry: &Pool,
    ) -> Result<Option<Arc<Org>>, TenancyError> {
        let Some(host) = host_from_parts(parts) else {
            return Ok(None);
        };
        // Apex only — no tenant resolution.
        if is_apex(&host, &self.apex_domain) {
            return Ok(None);
        }
        let st = state(registry);
        cached_org_by(
            registry,
            &st,
            &st.org_cache,
            &host,
            || Org::host_pattern.eq(host.clone()),
            |_, _| true,
        )
        .await
    }
}

// ---------------- RegisteredHostResolver ----------------

/// Match the `Host` header against an extra hostname registered in
/// [`rustango_org_hosts`](super::OrgHost), so one tenant can serve several
/// domains beyond its base `Org.host_pattern`.
///
/// Composed AFTER [`SubdomainResolver`] in the standard chain: the base
/// host keeps resolving exactly as it always did, and this only ever runs
/// on a host that would otherwise have found nothing. The feature is
/// purely additive — it cannot change where an existing request lands.
///
/// ## Missing table is not an error
///
/// The `rustango_org_hosts` table arrives with the generated system
/// migration chain, so a deployment that upgrades the binary and has not
/// yet run `migrate` does not have it. Propagating that error would turn
/// "you haven't migrated yet" into a 500 on **every** request, including
/// for tenants that never use extra hosts. So a failed lookup is logged
/// once and treated as "no match", which is the pre-upgrade behaviour to
/// the byte.
///
/// The apex never matches: a host row equal to it would hide the
/// console's fallback and every path-prefix tenant.
#[non_exhaustive]
pub struct RegisteredHostResolver {
    pub apex_domain: String,
}

impl RegisteredHostResolver {
    /// Construct from the apex, as [`SubdomainResolver::new`].
    #[must_use]
    pub fn new(apex_domain: impl Into<String>) -> Self {
        Self {
            apex_domain: apex_domain.into(),
        }
    }
}

/// Resolver caches, polls and breakers for one registry pool. Kept per
/// registry so two registries in one process never share them.
struct RegistryState {
    /// Base `Host` → [`Org`] (`None` = known miss).
    ///
    /// [`SubdomainResolver`] runs first in the standard chain, so uncached
    /// it cost one registry `SELECT` per request — the registry's hot-path
    /// SPOF. The whole `Org` is stored, not its id, so a hit costs zero
    /// queries. Bounded and negatively cached: the keys are attacker-supplied.
    org_cache: HostTtlCache<Arc<Org>>,
    /// Extra hostname → [`Org`] (`None` = known miss). Same reasons as
    /// `org_cache`; negative entries matter most here, as only hosts the
    /// base resolver missed reach this one.
    host_cache: HostTtlCache<Arc<Org>>,
    /// `/<first segment>` → [`Org`] by `path_prefix` (`None` = known miss).
    /// The apex dispatch asks it on every apex request.
    prefix_cache: HostTtlCache<Arc<Org>>,
    /// Header slug → [`Org`] by `slug` (`None` = known miss). The page cache
    /// resolves on every hit, so uncached it cost one registry query each.
    slug_cache: HostTtlCache<Arc<Org>>,
    /// Listener port → [`Org`] by `port` (`None` = known miss).
    port_cache: HostTtlCache<Arc<Org>>,
    /// Org id → active [`Org`] (`None` = gone or inactive). Long-lived MCP
    /// streams re-check their tenant here instead of querying each.
    id_cache: HostTtlCache<Arc<Org>>,
    /// Last `rustango_orgs` fingerprint seen, so this pod notices another
    /// pod's writes without a shared cache. See [`sync_org_generation`].
    org_gen: GenerationPoll<crate::core::tenant::OrgGeneration>,
    /// Same as `org_gen`, for `rustango_org_hosts`.
    host_gen: GenerationPoll<super::org_host::Generation>,
    /// Fails fast while the registry is unreachable. Tenant resolution runs
    /// before everything else, so an outage is otherwise paid per request.
    /// The caller still gets `Err`, just in microseconds.
    registry_down: Breaker,
    /// Backs off while the host table is missing. An error is not a
    /// miss, so it can't be cached as one; without this the error path is
    /// uncached and unthrottled.
    host_table_down: Breaker,
    /// Fails fast after any other failed host lookup. Not `registry_down`: a
    /// fault of this one table must not stop the tenants' own hosts.
    host_lookup_down: Breaker,
}

impl RegistryState {
    const fn new() -> Self {
        Self {
            org_cache: HostTtlCache::new(CACHE_TTL, CACHE_MAX),
            host_cache: HostTtlCache::new(CACHE_TTL, CACHE_MAX),
            prefix_cache: HostTtlCache::new(CACHE_TTL, CACHE_MAX),
            slug_cache: HostTtlCache::new(CACHE_TTL, CACHE_MAX),
            port_cache: HostTtlCache::new(CACHE_TTL, CACHE_MAX),
            id_cache: HostTtlCache::new(CACHE_TTL, CACHE_MAX),
            org_gen: GenerationPoll::new(),
            host_gen: GenerationPoll::new(),
            registry_down: Breaker::new(),
            host_table_down: Breaker::new(),
            host_lookup_down: Breaker::new(),
        }
    }

    /// Drop every cache: each holds whole `Org` rows. See [`invalidate_org_cache`].
    fn invalidate_orgs(&self) {
        self.org_cache.clear();
        self.host_cache.clear();
        self.prefix_cache.clear();
        self.slug_cache.clear();
        self.port_cache.clear();
        self.id_cache.clear();
    }
}

/// Registries tracked at once. Each entry holds a clone of its pool, so a
/// dropped registry's idle connections stay open until evicted or
/// `close()`d; accepted, as the cap bounds it. Closed pools go first, then
/// the oldest, which only restarts from empty caches.
const REGISTRY_MAX: usize = 8;

/// One [`RegistryState`] per registry pool, oldest first.
static STATES: std::sync::RwLock<Vec<(PoolId, Arc<RegistryState>)>> =
    std::sync::RwLock::new(Vec::new());

/// The state for `registry`, created on first use.
fn state(registry: &Pool) -> Arc<RegistryState> {
    let find = |v: &[(PoolId, Arc<RegistryState>)]| {
        v.iter()
            .find(|(id, _)| id.is(registry))
            .map(|(_, s)| s.clone())
    };
    if let Some(s) = find(&STATES.read().unwrap_or_else(PoisonError::into_inner)) {
        return s;
    }
    let mut states = STATES.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(s) = find(&states) {
        return s;
    }
    if states.len() >= REGISTRY_MAX {
        let victim = states
            .iter()
            .position(|(id, _)| id.is_closed())
            .unwrap_or(0);
        states.remove(victim);
    }
    let s = Arc::new(RegistryState::new());
    states.push((PoolId::of(registry), s.clone()));
    s
}

/// Run `f` on every registry's state.
fn each_state(f: impl Fn(&RegistryState)) {
    for (_, s) in STATES.read().unwrap_or_else(PoisonError::into_inner).iter() {
        f(s);
    }
}

/// How long a failed host-table lookup suppresses further attempts.
/// Shares the fingerprint poll's interval, so one env var tunes both.
fn host_table_retry_after() -> Duration {
    gen_check_every().unwrap_or(GEN_CHECK_EVERY_DEFAULT)
}

/// One TTL and one cap for both caches, so they cannot drift apart the
/// way the two hand-written copies did.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(30);
const CACHE_MAX: usize = 1024;

/// Drop every cached resolution that carries `Org` data — **both**
/// caches.
///
/// Call after any write to `rustango_orgs`, so the pod that made the
/// change sees it immediately rather than waiting out the TTL. Other
/// pods converge via the registry fingerprint — see
/// `sync_org_generation`.
///
/// Clearing the extra-host cache as well is not incidental. It holds whole
/// `Org` rows and does not re-check `active` on a hit, so without this a
/// suspended tenant's extra hosts would keep serving while its base host
/// 404s.
/// One function so a caller cannot get half of it right.
///
/// Clears the caches of every registry in the process.
pub fn invalidate_org_cache() {
    each_state(RegistryState::invalidate_orgs);
    ORG_WRITES.send_replace(());
}

/// Ticks on every [`invalidate_org_cache`]: no tenant data, only "re-read".
static ORG_WRITES: std::sync::LazyLock<tokio::sync::watch::Sender<()>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::Sender::new(()));

/// Ticks when this process wrote `rustango_orgs`, so tenant job workers
/// re-read the org list at once.
#[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
pub(crate) fn org_writes() -> tokio::sync::watch::Receiver<()> {
    ORG_WRITES.subscribe()
}

/// Drop the base-host cache if another process changed `rustango_orgs`.
///
/// Cheap to call on every resolve: it does nothing at all until the poll
/// interval has passed. Shares [`gen_check_every`] with the host-table
/// poll, so one env var tunes both and a deployment that disables
/// polling disables both.
async fn sync_org_generation(registry: &Pool, st: &RegistryState) {
    st.org_gen
        .sync(
            gen_check_every(),
            || async {
                // Through the breaker, not around it. A direct
                // `org::generation` call would wait out the pool's
                // acquire timeout on an unreachable registry — and
                // base-host traffic reaches this poll on every request,
                // so that would put a stall straight
                // back on the hot path. Declining is not a failure: the
                // breaker is already throttling, and the claim has
                // already backed this poll off for a full interval.
                if registry_is_down(st) {
                    return Ok(None);
                }
                crate::core::tenant::org_generation(registry)
                    .await
                    .map(Some)
            },
            |e| {
                st.registry_down.open();
                st.org_gen.warn_once(|| {
                    tracing::warn!(
                        target: "rustango::tenancy::resolver",
                        error = %e,
                        "could not read the rustango_orgs fingerprint; this pod will \
                         not notice tenants created or suspended by other processes \
                         until its own cache entries expire"
                    );
                });
            },
            // Clears the extra-host cache as well, and must: it holds
            // whole `Org` rows too, so an extra hostname pointing at a
            // tenant that has since been suspended has to stop resolving
            // on the same bound as its base host does.
            // A purged tenant made again numbers its content types anew.
            || {
                st.invalidate_orgs();
                crate::orm::contenttypes::clear_cache();
            },
        )
        .await;
}

/// Forget the org fingerprint and the base-host cache of every registry
/// (test hook — see [`crate::testkit`]).
#[cfg(any(test, feature = "testkit"))]
pub(crate) fn reset_org_cache() {
    each_state(|s| {
        s.org_gen.reset();
        s.invalidate_orgs();
    });
}

/// Default interval between fingerprint reads — the bound on how long
/// another pod can serve a stale answer.
const GEN_CHECK_EVERY_DEFAULT: Duration = Duration::from_secs(5);

/// Env override for [`GEN_CHECK_EVERY_DEFAULT`], in seconds. `0` disables
/// cross-process polling entirely.
///
/// A hard-coded constant is the wrong shape for this: a single-process
/// deployment gains nothing from the poll, a cross-region registry wants a
/// longer interval, and an operator who needs tighter convergence wants a
/// shorter one. None of them should have to fork the crate, and this runs
/// on the path that must not acquire new ways to fail.
const GEN_CHECK_ENV: &str = "RUSTANGO_HOST_GEN_CHECK_SECS";

/// How long another pod may keep serving an `Org` row this pod switched off
/// or re-keyed: two fingerprint polls, capped by the cache TTL. An in-place
/// edit does not move the fingerprint: [`org_edit_settles_within`].
pub(crate) fn org_change_settles_within() -> Duration {
    gen_check_every().map_or(CACHE_TTL, |every| (every * 2).min(CACHE_TTL))
}

/// How long another pod may keep serving an `Org` row edited in place, as
/// after a new `database_url`: only the cache TTL ends it.
pub(crate) fn org_edit_settles_within() -> Duration {
    #[cfg(feature = "testkit")]
    if super::decommission::SKIP_SETTLE.load(std::sync::atomic::Ordering::Relaxed) {
        return Duration::ZERO;
    }
    CACHE_TTL
}

/// Resolved once — reading and parsing an env var on every resolve would
/// cost more than the check it is gating.
pub(crate) fn gen_check_every() -> Option<Duration> {
    static CACHED: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| match std::env::var(GEN_CHECK_ENV) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(_) => {
                tracing::warn!(
                    target: "rustango::tenancy::resolver",
                    value = %raw,
                    "{GEN_CHECK_ENV} is not a whole number of seconds; \
                     falling back to the default interval"
                );
                Some(GEN_CHECK_EVERY_DEFAULT)
            }
        },
        Err(_) => Some(GEN_CHECK_EVERY_DEFAULT),
    })
}

/// Drop the local cache if another process changed the host table.
///
/// Cheap to call on every resolve: it does nothing at all until
/// [`GEN_CHECK_EVERY`] has passed.
async fn sync_generation(registry: &Pool, st: &RegistryState) {
    st.host_gen
        .sync(
            gen_check_every(),
            || async { super::org_host::generation(registry).await.map(Some) },
            |e| {
                // Never fail a request over a cache refresh — but do not
                // fail silently either. Cross-pod invalidation being dead
                // is invisible from the outside until a host 404s on some
                // pods and not others, which is near-impossible to
                // correlate after the fact.
                st.host_gen.warn_once(|| {
                    tracing::warn!(
                        target: "rustango::tenancy::resolver",
                        error = %e,
                        "could not read the rustango_org_hosts fingerprint; this pod \
                         will not notice host changes made by other processes until \
                         its own cache entries expire"
                    );
                });
            },
            // Clears negative entries too, and must: a hostname cached as
            // a known-miss is exactly what an add on another pod
            // invalidates. The cost is that a registry with a steady
            // write stream keeps every pod's negative cache short-lived,
            // which is the deliberate trade — a stale 404 on a real
            // customer domain is worse than a repeated lookup on a
            // sprayed one, and `CACHE_MAX` still bounds the latter.
            || st.host_cache.clear(),
        )
        .await;
}

/// Forget the generation state entirely.
///
/// `pub(crate)` and surfaced through [`crate::testkit`] rather than being
/// `pub` here: as public API of `rustango::tenancy` these would be
/// permanent semver surface that any downstream crate could call in
/// production, silently defeating cross-process invalidation for the life
/// of the process. `#[doc(hidden)]` hides a name from rustdoc, not from
/// the compiler.
#[cfg(any(test, feature = "testkit"))]
pub(crate) fn reset_generation() {
    each_state(|s| {
        s.host_gen.reset();
        // A test that exercised an absent table would otherwise suppress
        // the lookup for its next resolve.
        s.host_table_down.close();
        s.host_lookup_down.close();
    });
}

/// Make the next resolve re-read the fingerprint immediately instead of
/// waiting out the poll interval, so a cross-pod test proves the bound
/// without sleeping through it.
#[cfg(any(test, feature = "testkit"))]
pub(crate) fn expire_generation() {
    // Back-date past the *effective* interval, not the default one —
    // with a longer interval configured, subtracting the default would
    // leave the entry un-due and make this hook a no-op again.
    let interval = gen_check_every().unwrap_or(GEN_CHECK_EVERY_DEFAULT);
    each_state(|s| s.host_gen.expire(interval * 2, *PROCESS_START));
}

/// Earliest `Instant` this process can name. Used as a saturating floor
/// by [`expire_generation`].
#[cfg(any(test, feature = "testkit"))]
static PROCESS_START: std::sync::LazyLock<std::time::Instant> =
    std::sync::LazyLock::new(std::time::Instant::now);

/// Drop cached resolutions. Called after a host is bound, unbound or
/// toggled so the admin's next request reflects the change instead of
/// waiting out the TTL.
///
/// Clears everything rather than one key: a rename is a remove plus an add,
/// and the map is small and cheap to refill. Clears every registry's cache.
pub fn invalidate_host_cache() {
    each_state(|s| s.host_cache.clear());
}

shared_resolver!(RegisteredHostResolver);

impl RegisteredHostResolver {
    async fn shared(
        &self,
        parts: &Parts,
        registry: &Pool,
    ) -> Result<Option<Arc<Org>>, TenancyError> {
        let Some(host) = host_from_parts(parts) else {
            return Ok(None);
        };
        if is_apex(&host, &self.apex_domain) {
            return Ok(None);
        }
        // Pick up a host added or toggled by another pod before trusting
        // anything cached here. Throttled — see `GEN_CHECK_EVERY`.
        let st = state(registry);
        sync_generation(registry, &st).await;
        // The cached value is an org, so a changed org row counts too.
        sync_org_generation(registry, &st).await;
        // Cached, including the miss — see `RegistryState::host_cache`.
        match st.host_cache.get(&host) {
            Cached::Miss => return Ok(None),
            Cached::Hit(org) => return Ok(Some(org)),
            Cached::Absent => {}
        }
        let flight = st.host_cache.single_flight(&host).await;
        match st.host_cache.get(&host) {
            Cached::Miss => return Ok(None),
            Cached::Hit(org) => return Ok(Some(org)),
            Cached::Absent => {}
        }
        // The table was missing very recently — don't re-ask on every
        // request. See `RegistryState::host_table_down`. Pre-upgrade
        // behaviour is "no match", which is what we return anyway, so
        // backing off costs nothing and stops a per-request storm against
        // a registry that is already in trouble.
        if st.host_table_down.is_open(host_table_retry_after()) {
            return Ok(None);
        }
        if registry_is_down(&st) || st.host_lookup_down.is_open(REGISTRY_RETRY_AFTER) {
            return Err(registry_unavailable());
        }
        let rows = match super::OrgHost::objects()
            .where_(super::OrgHost::hostname.eq(host.clone()))
            .where_(super::OrgHost::enabled.eq(true))
            .fetch(registry)
            .await
        {
            Ok(rows) => {
                st.host_table_down.close();
                st.host_lookup_down.close();
                rows
            }
            // The host may well be a tenant's: no answer is not "no tenant".
            Err(e) if !e.is_missing_table() => {
                if !e.is_row_decode() {
                    st.host_lookup_down.open();
                }
                st.host_lookup_down.warn_once(|| {
                    tracing::warn!(
                        target: "rustango::tenancy::resolver",
                        error = %e,
                        "could not read rustango_org_hosts; requests to extra tenant \
                         hostnames fail until it can be read"
                    );
                });
                return Err(TenancyError::Driver(driver_from_exec(e)));
            }
            Err(e) => {
                st.host_table_down.open();
                st.host_table_down.warn_once(|| {
                    tracing::warn!(
                        target: "rustango::tenancy::resolver",
                        error = %e,
                        "could not read rustango_org_hosts; extra tenant hostnames \
                         are inactive until `migrate` creates the table"
                    );
                });
                return Ok(None);
            }
        };
        let Some(row) = rows.into_iter().next() else {
            flight.put(None);
            return Ok(None);
        };
        // Resolve the row to its Org once, then cache the Org itself.
        // Caching `row.org_id` instead would make every later hit pay
        // this same fetch.
        let found = find_active_org_by(registry, &st, Org::id.eq(row.org_id), |_| true)
            .await?
            .map(Arc::new);
        flight.put(found.clone());
        Ok(found)
    }
}

// ---------------- PathPrefixResolver ----------------

/// Match the request URL's first path segment against
/// `Org.path_prefix`. Opt-in — not in `ChainResolver::standard()`.
///
/// A request to `app.com/acme/dashboard` matches an org with
/// `path_prefix = "/acme"`. The leading slash is required in the
/// stored value; the resolver builds the candidate as `"/<segment>"`
/// before lookup. Empty path or apex (`"/"`) returns `Ok(None)`.
pub struct PathPrefixResolver;

shared_resolver!(PathPrefixResolver);

impl PathPrefixResolver {
    async fn shared(
        &self,
        parts: &Parts,
        registry: &Pool,
    ) -> Result<Option<Arc<Org>>, TenancyError> {
        let path = parts.uri.path();
        let Some(first) = path
            .trim_start_matches('/')
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let candidate = format!("/{first}");
        let st = state(registry);
        cached_org_by(
            registry,
            &st,
            &st.prefix_cache,
            &candidate,
            || Org::path_prefix.eq(candidate.clone()),
            |org, key| org.path_prefix.as_deref() == Some(key),
        )
        .await
    }
}

/// Look `key` up in `cache`, else run [`find_active_org_by`] once for all
/// waiters and cache the answer, a miss included. Same invalidation as the
/// host lookups. `exact` drops a row the database only found by ignoring case,
/// as MySQL does, so every backend answers the same.
async fn cached_org_by<F>(
    registry: &Pool,
    st: &RegistryState,
    cache: &HostTtlCache<Arc<Org>>,
    key: &str,
    filter: impl FnOnce() -> F,
    exact: fn(&Org, &str) -> bool,
) -> Result<Option<Arc<Org>>, TenancyError>
where
    F: Into<rustango::core::TypedFilter<Org>>,
{
    // Another pod's create or suspend counts before anything cached here.
    sync_org_generation(registry, st).await;
    match cache.get(key) {
        Cached::Miss => return Ok(None),
        Cached::Hit(org) => return Ok(Some(org)),
        Cached::Absent => {}
    }
    // One query per key; the callers behind it read what it cached.
    let flight = cache.single_flight(key).await;
    match cache.get(key) {
        Cached::Miss => return Ok(None),
        Cached::Hit(org) => return Ok(Some(org)),
        Cached::Absent => {}
    }
    let found = find_active_org_by(registry, st, filter(), |org| exact(org, key))
        .await?
        .map(Arc::new);
    // The miss too: an unregistered host would otherwise cost a query each time.
    flight.put(found.clone());
    Ok(found)
}

/// The active org with `id`, from the resolver's cache: one registry query
/// per id per TTL, cleared with the other org caches on a write or a
/// fingerprint change.
///
/// # Errors
/// A registry failure, or the breaker open.
#[cfg(any(feature = "mcp", feature = "sso"))]
pub(crate) async fn active_org_by_id(
    registry: &Pool,
    id: i64,
) -> Result<Option<Org>, TenancyError> {
    let st = state(registry);
    owned(
        cached_org_by(
            registry,
            &st,
            &st.id_cache,
            &id.to_string(),
            || Org::id.eq(id),
            |_, _| true,
        )
        .await,
    )
}

/// Whether `candidate` (`/<segment>`) was looked up and cached, hit or miss.
#[cfg(all(test, feature = "sqlite"))]
pub(crate) fn prefix_looked_up(registry: &Pool, candidate: &str) -> bool {
    !matches!(state(registry).prefix_cache.get(candidate), Cached::Absent)
}

/// [`PathPrefixResolver`] on the apex host only, where a path-prefix
/// tenant lives: another host's path never picks a tenant.
pub(crate) struct ApexPathPrefixResolver {
    apex: String,
}

impl ApexPathPrefixResolver {
    pub(crate) fn new(apex: impl Into<String>) -> Self {
        Self { apex: apex.into() }
    }
}

shared_resolver!(ApexPathPrefixResolver);

impl ApexPathPrefixResolver {
    async fn shared(
        &self,
        parts: &Parts,
        registry: &Pool,
    ) -> Result<Option<Arc<Org>>, TenancyError> {
        if !host_is_apex(&parts.headers, &parts.uri, &self.apex) {
            return Ok(None);
        }
        PathPrefixResolver.shared(parts, registry).await
    }
}

// ---------------- HeaderResolver ----------------

/// Match a user-chosen HTTP header value against `Org.slug`.
///
/// Useful for API-only deployments where every request carries an
/// explicit tenant identifier (`X-Org: acme`). The default header
/// is `X-Org`; configure via [`HeaderResolver::new`].
///
/// # Security
///
/// The header value comes straight from the client. Without an
/// [`Self::allow_only`] allowlist, an attacker who reaches the
/// resolver chain can request *any* tenant by name; defense-in-depth
/// against IDOR therefore depends on every downstream handler
/// checking `Tenant`-scoped authorization. For API-key or
/// JWT-authenticated deployments where the credential is itself
/// tenant-scoped this is fine; for ambient-cookie deployments,
/// always pair this resolver with `allow_only`.
///
/// On the prod tier `server::Builder` and `Cli` refuse to boot with it,
/// and [`ChainResolver::push`] and the tenant admin's `build` panic, until
/// [`Self::allow_only`] or [`Self::allow_any_tenant`] is set.
///
/// Not in [`ChainResolver::standard`]: push it yourself.
#[derive(Clone)]
#[non_exhaustive]
pub struct HeaderResolver {
    pub header_name: HeaderName,
    allowed: HeaderAllow,
}

/// Which tenants a [`HeaderResolver`] lets the client pick.
#[derive(Clone)]
enum HeaderAllow {
    /// Nothing said: refused at boot on the prod tier.
    Unset,
    Only(std::collections::HashSet<String>),
    /// Any tenant, with the app's reason.
    Any(&'static str),
}

impl HeaderResolver {
    /// Construct with a custom header name (case-insensitive).
    #[must_use]
    pub fn new(header_name: HeaderName) -> Self {
        Self {
            header_name,
            allowed: HeaderAllow::Unset,
        }
    }

    /// Restrict accepted header values to a fixed allowlist of slugs.
    /// Requests whose header value is not in the set resolve to
    /// `None` (the chain falls through to the next resolver, then to
    /// the operator-console fallback if nothing matches).
    ///
    /// ```ignore
    /// HeaderResolver::default().allow_only(["acme", "globex"])
    /// ```
    #[must_use]
    pub fn allow_only<I, S>(mut self, slugs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed = HeaderAllow::Only(slugs.into_iter().map(Into::into).collect());
        self
    }

    /// Let the client pick any registered tenant, with no allow list.
    /// Fine when every credential is tenant-scoped (API keys, JWTs);
    /// `reason` is logged at boot.
    ///
    /// # Panics
    /// If `reason` is blank.
    #[must_use]
    pub fn allow_any_tenant(mut self, reason: &'static str) -> Self {
        assert!(
            !reason.trim().is_empty(),
            "HeaderResolver::allow_any_tenant: say why any tenant may be picked"
        );
        self.allowed = HeaderAllow::Any(reason);
        self
    }
}

impl Default for HeaderResolver {
    /// `X-Org` is the recommended default header.
    fn default() -> Self {
        Self::new(HeaderName::from_static("x-org"))
    }
}

shared_resolver!(HeaderResolver, {
    /// Refuse to boot on the prod tier when the client may pick any
    /// tenant and the app never said so.
    fn check_boot(&self, tier: &str) -> Result<(), TenancyError> {
        match &self.allowed {
            HeaderAllow::Unset if crate::env::is_prod_tier(tier) => {
                Err(TenancyError::OpenHeaderResolver {
                    header: self.header_name.to_string(),
                })
            }
            HeaderAllow::Any(reason) => {
                // Once: the chain, the admin and the server each check it.
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    tracing::warn!(
                        target: "rustango::tenancy",
                        header = %self.header_name,
                        reason,
                        "the tenant header resolver lets a client pick any tenant",
                    );
                });
                Ok(())
            }
            _ => Ok(()),
        }
    }
});

impl HeaderResolver {
    async fn shared(
        &self,
        parts: &Parts,
        registry: &Pool,
    ) -> Result<Option<Arc<Org>>, TenancyError> {
        let Some(value) = parts.headers.get(&self.header_name) else {
            return Ok(None);
        };
        let slug = match value.to_str() {
            Ok(s) => s.trim(),
            Err(_) => return Ok(None),
        };
        if slug.is_empty() {
            return Ok(None);
        }
        // Allowlist short-circuit, before the DB lookup.
        if let HeaderAllow::Only(allowed) = &self.allowed {
            if !allowed.contains(slug) {
                return Ok(None);
            }
        }
        let st = state(registry);
        cached_org_by(
            registry,
            &st,
            &st.slug_cache,
            slug,
            || Org::slug.eq(slug.to_owned()),
            |org, key| org.slug == key,
        )
        .await
    }
}

// ---------------- PortResolver ----------------

/// Match the port the request was accepted on against `Org.port`.
/// Niche — used for hard-isolated tenant ports in compliance /
/// pen-test scenarios. Most deployments don't need this and
/// shouldn't put it in their resolver chain.
///
/// Reads the [`ListenerPort`] request extension, never the URI: an
/// absolute-form request line lets the client pick that port.
pub struct PortResolver;

/// The local port of the listener that accepted the request.
///
/// `server::Builder::serve` inserts it; when you serve yourself, add
/// `axum::Extension(ListenerPort(port))` per listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListenerPort(pub u16);

shared_resolver!(PortResolver);

impl PortResolver {
    async fn shared(
        &self,
        parts: &Parts,
        registry: &Pool,
    ) -> Result<Option<Arc<Org>>, TenancyError> {
        let Some(ListenerPort(port)) = parts.extensions.get::<ListenerPort>().copied() else {
            return Ok(None);
        };
        let st = state(registry);
        cached_org_by(
            registry,
            &st,
            &st.port_cache,
            &port.to_string(),
            || Org::port.eq(i32::from(port)),
            |_, _| true,
        )
        .await
    }
}

// ---------------- ChainResolver ----------------

/// Try each resolver in order; first `Ok(Some(_))` wins. `Ok(None)`
/// from one resolver falls through to the next; an `Err` short-
/// circuits (the caller usually surfaces it as 500).
///
/// [`ChainResolver::standard`] is `[SubdomainResolver, RegisteredHostResolver]`.
/// `HeaderResolver` and `PathPrefixResolver` are **not** in it —
/// operators add them explicitly when they need them.
pub struct ChainResolver {
    resolvers: Vec<Box<dyn OrgResolver>>,
}

impl ChainResolver {
    /// Empty chain. Use [`ChainResolver::push`] to add resolvers.
    #[must_use]
    pub fn new() -> Self {
        Self {
            resolvers: Vec::new(),
        }
    }

    /// Append a resolver to the chain. Returns `self` for builder
    /// ergonomics.
    ///
    /// # Panics
    /// On the prod tier, for a [`HeaderResolver`] with neither
    /// [`HeaderResolver::allow_only`] nor [`HeaderResolver::allow_any_tenant`].
    #[must_use]
    pub fn push<R: OrgResolver>(mut self, resolver: R) -> Self {
        assert_boot_safe(&resolver, "ChainResolver::push");
        self.resolvers.push(Box::new(resolver));
        self
    }

    /// Standard chain: the tenant's host, then its extra registered
    /// hosts. The `apex_domain` is the bare app domain (e.g.
    /// `"app.example.com"`) — `app.com` itself never resolves to a
    /// tenant; only its subdomains do.
    ///
    /// No `X-Org` fallback: a client header must not pick the tenant on
    /// a host nobody registered. Push a [`HeaderResolver`],
    /// ideally with [`HeaderResolver::allow_only`], to opt in.
    #[must_use]
    pub fn standard(apex_domain: impl Into<String>) -> Self {
        let apex_domain = apex_domain.into();
        Self::new()
            .push(SubdomainResolver::new(apex_domain.clone()))
            // After the base host: an extra hostname must never outrank a
            // tenant's own `host_pattern`, and until an operator registers
            // one the table is empty, so no existing deployment changes
            // behaviour.
            .push(RegisteredHostResolver::new(apex_domain))
    }
}

/// An **empty** chain, same as [`ChainResolver::new`]: it resolves no
/// tenant. Use [`ChainResolver::standard`] for a working chain.
impl Default for ChainResolver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl OrgResolver for ChainResolver {
    fn check_boot(&self, tier: &str) -> Result<(), TenancyError> {
        self.resolvers.iter().try_for_each(|r| r.check_boot(tier))
    }

    async fn resolve(&self, parts: &Parts, registry: &Pool) -> Result<Option<Org>, TenancyError> {
        owned(
            self.resolve_shared_in(parts, &TenantRegistry::new(registry.clone()))
                .await,
        )
    }

    async fn resolve_in(
        &self,
        parts: &Parts,
        registry: &TenantRegistry,
    ) -> Result<Option<Org>, TenancyError> {
        owned(self.resolve_shared_in(parts, registry).await)
    }

    async fn resolve_shared_in(
        &self,
        parts: &Parts,
        registry: &TenantRegistry,
    ) -> Result<Option<Arc<Org>>, TenancyError> {
        for resolver in &self.resolvers {
            // This runs before the request timeout, and one lookup holds up
            // every request for its host.
            let found = resolver.resolve_shared_in(parts, registry);
            match crate::sql::within(registry.pool(), found).await?? {
                Some(org) => {
                    // The one funnel every request path goes through —
                    // extractors, tenant admin, operator console. Publish
                    // the identity here and every log line downstream can
                    // name it. See `crate::middleware::tenant_log`.
                    crate::middleware::tenant_log::record(&org.slug, org.id.get().copied());
                    return Ok(Some(org));
                }
                None => continue,
            }
        }
        Ok(None)
    }
}

// ---------------- helpers ----------------

/// Whether the request's host is the apex, ignoring case like every
/// other host comparison here.
pub(crate) fn host_is_apex(headers: &http::HeaderMap, uri: &http::Uri, apex: &str) -> bool {
    host_of(headers, uri).is_some_and(|h| is_apex(&h, apex))
}

/// `host` (already normalised) is `apex`; the apex comes from config, the
/// env or a struct literal, so its trailing dot is dropped here.
fn is_apex(host: &str, apex: &str) -> bool {
    host.eq_ignore_ascii_case(apex.strip_suffix('.').unwrap_or(apex))
}

/// Pull the host name from the request, normalised by
/// [`crate::http::urls::normalize_host`] (no port, lowercase, no trailing dot).
/// Tries the `Host` header, then `uri.host()` (HTTP/2 `:authority`,
/// absolute-form URIs).
///
/// Case-folding is not cosmetic: hostnames are case-insensitive per RFC
/// 4343, but the caches below are keyed on this string, and the string
/// comes straight from a client-supplied `Host` header. Without folding,
/// `ACME.app.test` and `AcMe.app.test` are distinct keys for one tenant —
/// so a few thousand case variants of a real host fill a bounded map with
/// duplicates, evicting genuine entries and taking a write lock on the
/// shared cache each time.
fn host_from_parts(parts: &Parts) -> Option<String> {
    host_of(&parts.headers, &parts.uri)
}

fn host_of(headers: &http::HeaderMap, uri: &http::Uri) -> Option<String> {
    if let Some(value) = headers.get(http::header::HOST) {
        if let Ok(s) = value.to_str() {
            return crate::http::urls::normalize_host(s);
        }
    }
    uri.host().and_then(crate::http::urls::normalize_host)
}

/// How long a recorded failure suppresses further attempts.
///
/// Short on purpose. It caps the damage of an outage without meaningfully
/// delaying recovery: at most one probe per second reaches a registry
/// that is still down, and a registry that has come back is picked up
/// within a second of the next request.
pub(crate) const REGISTRY_RETRY_AFTER: Duration = Duration::from_secs(1);

/// True when a recent registry lookup failed and the retry window has
/// not elapsed.
fn registry_is_down(st: &RegistryState) -> bool {
    st.registry_down.is_open(REGISTRY_RETRY_AFTER)
}

/// The error returned while the breaker is open. Mirrors what the pool
/// itself produces so callers cannot tell the two apart.
fn registry_unavailable() -> TenancyError {
    TenancyError::Driver(sqlx::Error::PoolTimedOut)
}

/// Run `Org::objects().where_(filter).where_(active=true)` and
/// return the first match that passes `exact`. Helper extracted because
/// every resolver shape ends in this same query.
async fn find_active_org_by<F>(
    registry: &Pool,
    st: &RegistryState,
    filter: F,
    exact: impl Fn(&Org) -> bool,
) -> Result<Option<Org>, TenancyError>
where
    F: Into<rustango::core::TypedFilter<Org>>,
{
    // A very recent failure means the registry is unreachable; don't
    // queue behind it. See `RegistryState::registry_down`.
    if registry_is_down(st) {
        return Err(registry_unavailable());
    }

    let typed: rustango::core::TypedFilter<Org> = filter.into();
    let result: Result<Vec<Org>, _> = Org::objects()
        .where_(typed)
        .where_(Org::active.eq(true))
        // Deterministic if two rows ever match: the oldest org wins.
        .order_by(&[("id", false)])
        .fetch(registry)
        .await;

    match result {
        Ok(rows) => {
            st.registry_down.close();
            Ok(rows.into_iter().find(exact))
        }
        // The registry answered; one tenant's row is bad. Failing every
        // tenant fast for it would turn one bad row into an outage.
        Err(e) if e.is_row_decode() => {
            st.registry_down.close();
            tracing::error!(
                target: "rustango::tenancy::resolver",
                error = %e,
                "a tenant row in rustango_orgs cannot be read; `manage tenants-check` lists it",
            );
            Err(TenancyError::Driver(driver_from_exec(e)))
        }
        Err(e) => {
            st.registry_down.open();
            st.registry_down.warn_once(|| {
                tracing::warn!(
                    target: "rustango::tenancy::resolver",
                    error = %e,
                    "registry lookup failed; tenant resolution is failing fast for \
                     up to {}s at a time until it recovers",
                    REGISTRY_RETRY_AFTER.as_secs(),
                );
            });
            Err(TenancyError::Driver(driver_from_exec(e)))
        }
    }
}

/// Close every registry's breaker (test hook — see [`crate::testkit`]).
#[cfg(any(test, feature = "testkit"))]
pub(crate) fn reset_registry_breaker() {
    each_state(|s| s.registry_down.close());
}

/// MCP streams re-check their tenant from the cache, not the registry.
#[cfg(all(test, feature = "sqlite", feature = "mcp"))]
#[tokio::test]
async fn active_org_by_id_answers_from_the_cache() {
    let _g = isolated().await;
    let pool = Pool::connect("sqlite:file:resolver_id_cache?mode=memory&cache=shared")
        .await
        .unwrap();
    crate::testkit::create_tables_for::<Org>(&pool)
        .await
        .unwrap();
    let mut org = crate::testkit::org_with(|o| {
        o.slug = "idc".into();
    });
    org.insert(&pool).await.unwrap();
    let id = *org.id.get().unwrap();
    assert!(active_org_by_id(&pool, id).await.unwrap().is_some());
    crate::sql::raw_execute_pool("DROP TABLE rustango_orgs", Vec::new(), &pool)
        .await
        .unwrap();
    assert!(
        active_org_by_id(&pool, id).await.unwrap().is_some(),
        "asked the registry again"
    );
    invalidate_org_cache();
    assert!(active_org_by_id(&pool, id).await.is_err());
}

/// Serializes lib tests that resolve through this module's globals and
/// starts each from a closed breaker and empty caches.
#[cfg(all(test, feature = "sqlite"))]
pub(crate) async fn isolated() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let guard = LOCK.lock().await;
    reset_registry_breaker();
    reset_org_cache();
    reset_generation();
    invalidate_host_cache();
    guard
}

/// Convert an `ExecError` into the `sqlx::Error` shape `TenancyError`
/// stores. We don't want `TenancyError::Driver` to wrap the full
/// `ExecError` because it carries `QueryError`/`SqlError` shapes
/// that don't apply to resolver lookups; we surface only the
/// driver-level cause.
fn driver_from_exec(e: rustango::sql::ExecError) -> rustango::sql::sqlx::Error {
    use crate::sql::ExecError;
    match e {
        ExecError::Driver(err) => err,
        // Resolver queries are simple `where_(... eq ...)` lookups
        // — Query/Sql shape errors here would be a rustango bug,
        // not a user error. Wrap as a synthetic driver error so
        // callers don't need to match every ExecError variant.
        other => rustango::sql::sqlx::Error::Protocol(format!("resolver query: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lock in the HeaderResolver allowlist behaviour at the
    // builder level. The full resolve() path requires a live Pool +
    // Org row; that's exercised in the tenant_extractor_*_live tests.
    // These unit tests guarantee the builder semantics so a refactor
    // can't silently drop the allowlist set.

    #[test]
    fn default_has_no_allowlist() {
        let r = HeaderResolver::default();
        assert!(
            matches!(r.allowed, HeaderAllow::Unset),
            "default resolver should not have an allowlist"
        );
    }

    /// With no allow list and no reason, the prod tier refuses to boot.
    #[test]
    fn a_bare_header_resolver_refuses_the_prod_tier() {
        let bare = HeaderResolver::default();
        for tier in ["prod", "Production"] {
            assert!(
                matches!(
                    bare.check_boot(tier),
                    Err(TenancyError::OpenHeaderResolver { ref header }) if header == "x-org"
                ),
                "{tier}"
            );
        }
        for tier in ["", "dev", "test", "staging"] {
            assert!(bare.check_boot(tier).is_ok(), "{tier}");
        }
        assert!(bare.clone().allow_only(["acme"]).check_boot("prod").is_ok());
        let any = bare.allow_any_tenant("every credential is tenant-scoped");
        assert!(any.check_boot("prod").is_ok());
    }

    #[test]
    #[should_panic(expected = "say why any tenant may be picked")]
    fn allow_any_tenant_refuses_a_blank_reason() {
        let _ = HeaderResolver::default().allow_any_tenant("");
    }

    /// `APP.test` is the apex, not a tenant host to fall through on.
    #[test]
    fn apex_match_ignores_case_and_port() {
        let mut h = http::HeaderMap::new();
        h.insert(http::header::HOST, "APP.Test:8080".parse().unwrap());
        let path: http::Uri = "/".parse().unwrap();
        assert!(host_is_apex(&h, &path, "app.test"));
        assert!(!host_is_apex(&h, &path, "acme.app.test"));
        let none = http::HeaderMap::new();
        assert!(!host_is_apex(&none, &path, "app.test"));
        // HTTP/2 carries the host in `:authority`, not `Host`.
        let h2: http::Uri = "https://app.test/x".parse().unwrap();
        assert!(host_is_apex(&none, &h2, "app.test"));
    }

    #[test]
    fn trailing_dot_host_is_the_same_host() {
        let mut h = http::HeaderMap::new();
        h.insert(http::header::HOST, "ACME.app.test.:8080".parse().unwrap());
        let path: http::Uri = "/".parse().unwrap();
        assert_eq!(host_of(&h, &path).as_deref(), Some("acme.app.test"));
        let mut apex = http::HeaderMap::new();
        apex.insert(http::header::HOST, "app.test.".parse().unwrap());
        assert!(host_is_apex(&apex, &path, "app.test"));
        let h2: http::Uri = "https://app.test./x".parse().unwrap();
        assert!(host_is_apex(&http::HeaderMap::new(), &h2, "app.test"));
    }

    /// A configured apex with a trailing dot still matches.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_trailing_dot_apex_matches() {
        let _iso = isolated().await;
        let mut h = http::HeaderMap::new();
        h.insert(http::header::HOST, "app.test".parse().unwrap());
        let path: http::Uri = "/".parse().unwrap();
        assert!(host_is_apex(&h, &path, "App.Test."));
        // The apex short-circuits before any registry query, so a lazy pool is enough.
        let pool = Pool::Sqlite(crate::sql::SqlitePool::connect_lazy("sqlite::memory:").unwrap());
        let parts = http::Request::builder()
            .uri("/")
            .header(http::header::HOST, "app.test.")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let r = SubdomainResolver::new("app.test.");
        assert!(r.resolve(&parts, &pool).await.unwrap().is_none());
    }

    /// A chain hands its members the registry through `resolve_in`, so a
    /// resolver that overrides only that one is reached.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_chain_calls_resolve_in_on_its_members() {
        struct InOnly(Arc<std::sync::atomic::AtomicBool>);
        #[async_trait]
        impl OrgResolver for InOnly {
            async fn resolve(&self, _: &Parts, _: &Pool) -> Result<Option<Org>, TenancyError> {
                unreachable!("the framework calls resolve_in")
            }
            async fn resolve_in(
                &self,
                _: &Parts,
                registry: &TenantRegistry,
            ) -> Result<Option<Org>, TenancyError> {
                assert_eq!(
                    registry.pool().dialect().kind(),
                    crate::sql::DialectKind::Sqlite
                );
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(None)
            }
        }
        let hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let chain = ChainResolver::new().push(InOnly(hit.clone()));
        let pool = Pool::Sqlite(crate::sql::SqlitePool::connect_lazy("sqlite::memory:").unwrap());
        let parts = http::Request::builder()
            .uri("/")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        assert!(chain.resolve(&parts, &pool).await.unwrap().is_none());
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst));
        let registry = TenantRegistry::new(pool);
        hit.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(chain.resolve_in(&parts, &registry).await.unwrap().is_none());
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A registry that never answers, as when its host is gone and the
    /// connections stay open.
    #[cfg(feature = "sqlite")]
    struct Silent;

    #[cfg(feature = "sqlite")]
    #[async_trait]
    impl OrgResolver for Silent {
        async fn resolve(&self, _: &Parts, _: &Pool) -> Result<Option<Org>, TenancyError> {
            std::future::pending().await
        }
    }

    /// The lookup runs before the request timeout, so it has a limit of its own.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_lookup_on_a_silent_registry_ends_as_an_outage() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let limit = pool.acquire_timeout() + std::time::Duration::from_secs(5);
        let (parts, ()) = http::Request::new(()).into_parts();
        let chain = ChainResolver::new().push(Silent);
        tokio::time::pause();
        let found = chain.resolve(&parts, &pool);
        let found = tokio::time::timeout(limit + std::time::Duration::from_secs(1), found)
            .await
            .expect("the lookup waits without a limit");
        use crate::tenancy::extractors::TenantRejection;
        let refused = TenantRejection::from(found.unwrap_err());
        assert!(
            matches!(refused, TenantRejection::Unavailable(_)),
            "{refused:?}"
        );
    }

    /// A cache hit shares the cached org: no copy of it per request.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_cache_hit_shares_the_cached_org() {
        let _iso = isolated().await;
        let pool = Pool::connect("sqlite:file:resolver_shared_hit?mode=memory&cache=shared")
            .await
            .unwrap();
        crate::testkit::create_tables_for::<Org>(&pool)
            .await
            .unwrap();
        let mut org = crate::testkit::org_with(|o| {
            o.slug = "shr".into();
            o.host_pattern = Some("shr.app.test".into());
        });
        org.insert(&pool).await.unwrap();
        let parts = http::Request::builder()
            .uri("/")
            .header(http::header::HOST, "shr.app.test")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let registry = TenantRegistry::new(pool);
        let chain = ChainResolver::standard("app.test");
        let first = chain.resolve_shared_in(&parts, &registry).await.unwrap();
        let again = chain.resolve_shared_in(&parts, &registry).await.unwrap();
        let (first, again) = (first.expect("resolved"), again.expect("cached"));
        assert_eq!(again.slug, "shr");
        assert!(Arc::ptr_eq(&first, &again), "the hit copied the org");
    }

    /// Another server's writes, as seen from this one: a new URL shows only
    /// when the cached row expires, a tenant switched off at the next poll.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_edit_in_place_outlives_the_fingerprint_poll() {
        use crate::sql::UpdaterPool as _;
        let _iso = isolated().await;
        let pool = Pool::connect("sqlite:file:resolver_in_place?mode=memory&cache=shared")
            .await
            .unwrap();
        crate::testkit::create_tables_for::<Org>(&pool)
            .await
            .unwrap();
        let mut org = crate::testkit::org_with(|o| {
            o.slug = "inplace".into();
            o.path_prefix = Some("/inplace".into());
            o.database_url = Some("sqlite::memory:?old".into());
        });
        org.insert(&pool).await.unwrap();
        let parts = http::Request::builder().uri("/inplace/x").body(()).unwrap();
        let parts = parts.into_parts().0;
        let url = async || {
            let org = PathPrefixResolver.resolve(&parts, &pool).await.unwrap();
            org.map(|o| o.database_url.unwrap())
        };
        let poll_due = || {
            let long_ago = GEN_CHECK_EVERY_DEFAULT * 2;
            state(&pool).org_gen.expire(long_ago, *PROCESS_START);
        };
        let old = Some("sqlite::memory:?old".to_owned());
        assert_eq!(url().await, old);

        let edit = || Org::objects().where_(Org::slug.eq("inplace".to_owned()));
        let new = Some("sqlite::memory:?new".to_owned());
        edit()
            .update()
            .set("database_url", new)
            .execute(&pool)
            .await
            .unwrap();
        poll_due();
        assert_eq!(url().await, old, "the poll saw an in-place edit");

        edit()
            .update()
            .set("active", false)
            .execute(&pool)
            .await
            .unwrap();
        poll_due();
        assert_eq!(url().await, None, "the poll missed the suspend");
    }

    /// A tenant purged and made again on another server numbers its content
    /// types anew, so the ids cached here go with the cached tenants.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_moved_fingerprint_forgets_content_type_ids() {
        use crate::orm::contenttypes::ContentType;
        let _iso = isolated().await;
        let pool = Pool::connect("sqlite:file:resolver_ct_ids?mode=memory&cache=shared")
            .await
            .unwrap();
        crate::testkit::create_tables_for::<Org>(&pool)
            .await
            .unwrap();
        crate::testkit::create_tables_for::<ContentType>(&pool)
            .await
            .unwrap();
        let seed = async |id: i64| {
            let mut ct = ContentType {
                id: crate::sql::Auto::Set(id),
                app_label: "shop".into(),
                model_name: "order".into(),
                table: "orders".into(),
            };
            ct.insert(&pool).await.unwrap();
            ct
        };
        let cached = async || {
            let ct = ContentType::get_by_natural_key(&pool, "shop", "order").await;
            *ct.unwrap().expect("seeded").id.get().unwrap()
        };
        let parts = http::Request::builder().uri("/any").body(()).unwrap();
        let parts = parts.into_parts().0;
        PathPrefixResolver.resolve(&parts, &pool).await.unwrap();
        let old = seed(3).await;
        assert_eq!(cached().await, 3);

        old.delete(&pool).await.unwrap();
        seed(2).await;
        let mut org = crate::testkit::org_with(|o| o.slug = "again".into());
        org.insert(&pool).await.unwrap();
        state(&pool)
            .org_gen
            .expire(GEN_CHECK_EVERY_DEFAULT * 2, *PROCESS_START);
        PathPrefixResolver.resolve(&parts, &pool).await.unwrap();
        assert_eq!(cached().await, 2, "an id from before the purge");
    }

    /// An IPv6 `Host` keeps its address, not just `[`.
    #[test]
    fn ipv6_host_keeps_the_address() {
        let mut h = http::HeaderMap::new();
        h.insert(http::header::HOST, "[::1]:8080".parse().unwrap());
        let path: http::Uri = "/".parse().unwrap();
        assert_eq!(host_of(&h, &path).as_deref(), Some("[::1]"));
        assert!(host_is_apex(&h, &path, "[::1]"));
    }

    /// At the cap a closed pool is evicted before the oldest live one.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_full_list_evicts_a_closed_pool_first() {
        let _iso = isolated().await;
        STATES.write().unwrap().clear();
        let mut pools = Vec::new();
        for _ in 0..REGISTRY_MAX {
            let p = Pool::connect("sqlite::memory:").await.unwrap();
            state(&p);
            pools.push(p);
        }
        pools[3].close().await;
        let extra = Pool::connect("sqlite::memory:").await.unwrap();
        state(&extra);
        let kept = |p: &Pool| STATES.read().unwrap().iter().any(|(id, _)| id.is(p));
        assert!(kept(&pools[0]), "the oldest live pool was evicted");
        assert!(!kept(&pools[3]), "the closed pool was kept");
        STATES.write().unwrap().clear();
    }

    #[test]
    fn allow_only_stores_slugs() {
        let r = HeaderResolver::default().allow_only(["acme", "globex"]);
        let HeaderAllow::Only(set) = r.allowed else {
            panic!("allow_only sets the slug set");
        };
        assert_eq!(set.len(), 2);
        assert!(set.contains("acme"));
        assert!(set.contains("globex"));
        assert!(!set.contains("attacker-tenant"));
    }

    #[test]
    fn allow_only_accepts_owned_strings() {
        // `Into<String>` bound — verify Vec<String> also works.
        let slugs: Vec<String> = vec!["a".into(), "b".into()];
        let r = HeaderResolver::default().allow_only(slugs);
        let HeaderAllow::Only(set) = r.allowed else {
            panic!("allow_only sets the slug set");
        };
        assert_eq!(set.len(), 2);
    }
}
