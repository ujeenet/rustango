//! Per-account login lockout. Stops credential stuffing and brute
//! force that gets past per-IP rate limits.
//!
//! Backed by the cache layer (in-memory or Redis). Each failed login
//! increments a counter. At the threshold the account locks for a set
//! time. A successful login clears the counter.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::auth::account_lockout::Lockout;
//! use rustango::cache::InMemoryCache;
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! let cache: Arc<dyn rustango::cache::Cache> = Arc::new(InMemoryCache::new());
//! let lockout = Lockout::new(cache)
//!     .max_attempts(5)
//!     .lockout_duration(Duration::from_secs(900));    // 15 min
//!
//! // Login handler:
//! let username = "alice";
//!
//! if lockout.is_locked(username).await {
//!     return Err("account temporarily locked — try again later");
//! }
//!
//! if !verify_credentials(username, password).await? {
//!     lockout.record_failure(username).await;
//!     return Err("bad credentials");
//! }
//!
//! lockout.clear(username).await;       // success → reset counter
//! issue_session(username).await
//! ```
//!
//! ## Per-account, not per-IP
//!
//! Per-IP limiting (`RateLimitLayer::per_ip`) catches one attacker
//! hitting one endpoint. Per-account lockout catches a botnet trying
//! the same username from thousands of IPs, where the account is the
//! only axis they all share. Run both.

use crate::boot_slot::BootSlot;
use crate::cache;
#[cfg(feature = "admin")]
use crate::env::Tier;
#[cfg(feature = "admin")]
use crate::weak_store::WeakStore;
use chrono::Utc;
#[cfg(feature = "admin")]
use std::sync::atomic;
#[cfg(feature = "admin")]
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::cache::{Cache, CacheError};
use crate::core::UserId;

/// Default attempts before lockout.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 5;
/// Default lockout duration (15 minutes).
pub const DEFAULT_LOCKOUT_DURATION_SECS: u64 = 900;

/// What [`Lockout::reserve`] did with an attempt.
#[derive(Debug)]
#[non_exhaustive]
pub enum Reservation {
    /// Counted; check the password, then report the slot.
    Counted(ReservedSlot),
    /// The account is locked.
    Locked,
    /// `max_attempts` attempts are already counted or in flight.
    Full,
}

/// One counted attempt, tied to the window it was counted in.
#[derive(Debug)]
#[must_use = "report the attempt, or it holds a slot until its window ends"]
pub struct ReservedSlot {
    /// `None` when the cache could not count it.
    window: Option<String>,
}

/// A resolved user, for [`Lockout::record_failure_for`] and its siblings.
/// User ids repeat across tenants, so a tenant's user names its tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum UserAccount {
    /// A user of the app's one user table, with no tenant. Give a second
    /// table (operators, say) a `Lockout` with its own `key_prefix`.
    Global(UserId),
    /// A user of one tenant's table.
    #[cfg(feature = "tenancy")]
    Tenant(crate::core::tenant::TenantSlug, UserId),
}

impl UserAccount {
    /// `uid:<id>`, or `uid:#org:<id>:<slug>:<id>` for a tenant's user.
    fn key(&self) -> String {
        match self {
            Self::Global(id) => format!("uid:{id}"),
            #[cfg(feature = "tenancy")]
            Self::Tenant(t, id) => format!("uid:{}:{id}", t.namespace()),
        }
    }
}

/// Per-account lockout tracker.
pub struct Lockout {
    /// Unset until first use for the default lockout: then the shared cache, else in-process.
    cache: OnceLock<Arc<dyn Cache>>,
    max_attempts: u32,
    lockout_duration: Duration,
    counter_ttl: Duration,
    key_prefix: String,
}

impl Lockout {
    /// New tracker with default thresholds (5 attempts in a fixed 1 hour
    /// window → 15 min lock).
    #[must_use]
    pub fn new(cache: Arc<dyn Cache>) -> Self {
        Self::with_cache_cell(OnceLock::from(cache::unobserved(cache)))
    }

    /// The default policy on the app's shared cache, picked at first use.
    pub(crate) fn on_shared_cache() -> Self {
        Self::with_cache_cell(OnceLock::new())
    }

    fn with_cache_cell(cache: OnceLock<Arc<dyn Cache>>) -> Self {
        Self {
            cache,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            lockout_duration: Duration::from_secs(DEFAULT_LOCKOUT_DURATION_SECS),
            counter_ttl: Duration::from_secs(3600),
            key_prefix: "lockout:".to_owned(),
        }
    }

    /// Override the attempts threshold.
    #[must_use]
    pub fn max_attempts(mut self, n: u32) -> Self {
        self.max_attempts = n.max(1);
        self
    }

    /// Override the lockout duration.
    #[must_use]
    pub fn lockout_duration(mut self, d: Duration) -> Self {
        self.lockout_duration = d;
        self
    }

    /// Override the fixed window failures are counted in. Defaults to
    /// 1 hour; a new window starts from zero.
    #[must_use]
    pub fn counter_ttl(mut self, d: Duration) -> Self {
        self.counter_ttl = d;
        self
    }

    /// Override the cache-key prefix. Defaults to `"lockout:"`. Useful
    /// when sharing one cache across multiple lockout namespaces (login
    /// vs MFA vs API key etc.).
    #[must_use]
    pub fn key_prefix(mut self, p: impl Into<String>) -> Self {
        self.key_prefix = p.into();
        self
    }

    /// Attempts counted per window before the account locks.
    #[cfg(all(test, feature = "admin", feature = "tenancy"))]
    pub(crate) fn attempt_limit(&self) -> u32 {
        self.max_attempts
    }

    /// How long a lock lasts once set.
    #[must_use]
    pub fn lock_duration(&self) -> Duration {
        self.lockout_duration
    }

    /// `true` when the counters live in this process only (an in-memory cache).
    #[must_use]
    pub fn is_process_local(&self) -> bool {
        self.cache().is_process_local()
    }

    /// `true` when the cache drops writes (`NullCache`), so no account ever locks.
    #[must_use]
    pub fn stores_nothing(&self) -> bool {
        self.cache().stores_nothing()
    }

    /// Check whether `account` is currently locked. Returns `true` to
    /// reject the login attempt; `false` to proceed with verification.
    pub async fn is_locked(&self, account: &str) -> bool {
        self.cache()
            .exists(&self.lock_key(account))
            .await
            .unwrap_or(false)
    }

    /// Record a failed login attempt. Returns the new attempt count.
    /// At `max_attempts` the account locks for `lockout_duration`.
    ///
    /// # Security note
    ///
    /// `account` becomes the cache key. If you pass the raw username
    /// from a login form, **an attacker can lock any user out** by
    /// sending failed logins for that name — a denial of service. Key
    /// on something the attacker cannot pick:
    /// - [`Self::record_failure_for`], which takes a resolved user and,
    ///   in a tenancy app, its tenant.
    /// - Or your own key, built only when the user exists.
    /// - Plus per-IP rate limiting upstream.
    pub async fn record_failure(&self, account: &str) -> u32 {
        // A failure while locked neither extends nor restarts the lock.
        if self.is_locked(account).await {
            return self.max_attempts;
        }
        // Atomic increment, never get-parse-set. A read-modify-write
        // loses updates under concurrent failed logins: several
        // attempts read the same value and write back the same `+1`,
        // so parallel guesses can out-run the threshold. `incr` is
        // atomic on `RedisCache`, `InMemoryCache` and `DatabaseCache`.
        //
        // A cache failure means this attempt is NOT counted and
        // lockout quietly stops engaging, so log it loudly. Failing
        // open is deliberate: a cache outage that locks every account
        // is its own denial of service.
        let counted = match self.count_failure(account).await {
            Ok(Some(n)) => n,
            Ok(None) => {
                tracing::warn!(
                    target: "rustango::account_lockout", account,
                    "account-lockout window could not be opened; this failed attempt is \
                     NOT counted"
                );
                0
            }
            Err(e) => {
                tracing::warn!(
                    target: "rustango::account_lockout", error = %e,
                    account,
                    "account-lockout counter failed; this failed attempt is NOT counted \
                     and lockout will not engage"
                );
                0
            }
        };
        let next = u32::try_from(counted).unwrap_or(u32::MAX);
        if next >= self.max_attempts {
            self.lock_and_reset(account).await;
        }
        next
    }

    /// Count an attempt before its password is checked, so a parallel
    /// burst cannot all pass [`Self::is_locked`] at once: at most
    /// `max_attempts` are counted or in flight per window. Report a
    /// counted one with [`Self::reserved_failed`],
    /// [`Self::reserved_succeeded`] or [`Self::release`]. A cache error
    /// admits the attempt, as in [`Self::record_failure`].
    pub async fn reserve(&self, account: &str) -> Reservation {
        if self.is_locked(account).await {
            return Reservation::Locked;
        }
        let uncounted = |e: Option<CacheError>| {
            tracing::warn!(target: "rustango::account_lockout", account, error = ?e, "account-lockout reservation NOT counted");
            Reservation::Counted(ReservedSlot { window: None })
        };
        let id = match self.window(account, true).await {
            Ok(Some(id)) => id,
            Ok(None) => return uncounted(None),
            Err(e) => return uncounted(Some(e)),
        };
        let key = self.window_counter_key(account, &id);
        let n = match self
            .cache()
            .incr(&key, 1, Some(self.window_left(&id)))
            .await
        {
            Ok(n) => n,
            Err(e) => return uncounted(Some(e)),
        };
        if n > i64::from(self.max_attempts) {
            self.decrement(&key, &id).await;
            return Reservation::Full;
        }
        // A failure may have locked between the check and the count.
        if self.is_locked(account).await {
            self.decrement(&key, &id).await;
            return Reservation::Locked;
        }
        Reservation::Counted(ReservedSlot { window: Some(id) })
    }

    /// Count an attempt only when it is the window's first and the account
    /// is not locked; `None`, counting nothing, otherwise or on a cache error.
    #[cfg(feature = "admin")]
    pub(crate) async fn reserve_sole(&self, account: &str) -> Option<ReservedSlot> {
        let id = self.window(account, true).await.ok().flatten()?;
        let key = self.window_counter_key(account, &id);
        let n = self
            .cache()
            .incr(&key, 1, Some(self.window_left(&id)))
            .await
            .ok()?;
        // Checked after the count: a lock is set before its window clears.
        if n != 1 || self.is_locked(account).await {
            self.decrement(&key, &id).await;
            return None;
        }
        Some(ReservedSlot { window: Some(id) })
    }

    /// A reserved attempt failed. Only failures lock: at `max_attempts`
    /// failures in the window, however many attempts are in flight.
    pub async fn reserved_failed(&self, account: &str, slot: ReservedSlot) {
        self.count_failed(account, slot, false).await;
    }

    /// A reserved second-factor code was wrong: a failure that a later right
    /// code clears again ([`Self::reserved_code_succeeded`]).
    #[cfg(feature = "totp")]
    pub(crate) async fn reserved_code_failed(&self, account: &str, slot: ReservedSlot) {
        self.count_failed(account, slot, true).await;
    }

    /// A reserved second-factor code was right: clear the failures wrong
    /// codes made in this window, never password ones, and give the slot back.
    #[cfg(feature = "totp")]
    pub(crate) async fn reserved_code_succeeded(&self, account: &str, slot: ReservedSlot) {
        if let Ok(Some(id)) = self.window(account, false).await {
            let codes_key = self.window_codes_key(account, &id);
            let codes = i64::from(self.read_count(&codes_key).await);
            if codes > 0 {
                let ttl = Some(self.window_left(&id));
                let failures = self.window_failures_key(account, &id);
                let attempts = self.window_counter_key(account, &id);
                for key in [&failures, &attempts] {
                    if let Ok(n) = self.cache().decr(key, codes, ttl).await {
                        if n < 0 {
                            let _ = self.cache().incr(key, -n, ttl).await;
                        }
                    }
                }
                let _ = self.cache().delete(&codes_key).await;
            }
        }
        self.release(account, slot).await;
    }

    /// Count a failure on the slot's window; `code` marks a wrong code.
    async fn count_failed(&self, account: &str, slot: ReservedSlot, code: bool) {
        let id = match slot.window {
            Some(id) => id,
            None => match self.window(account, true).await {
                Ok(Some(id)) => id,
                _ => return,
            },
        };
        let key = self.window_failures_key(account, &id);
        if code {
            let codes = self.window_codes_key(account, &id);
            let _ = self
                .cache()
                .incr(&codes, 1, Some(self.window_left(&id)))
                .await;
        }
        let failures = match self
            .cache()
            .incr(&key, 1, Some(self.window_left(&id)))
            .await
        {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(target: "rustango::account_lockout", account, error = %e, "account-lockout failure NOT counted");
                return;
            }
        };
        if failures >= i64::from(self.max_attempts) {
            self.lock_and_reset(account).await;
        }
    }

    /// A reserved attempt passed: clear the window's failures, or just
    /// give the slot back when there are none. Never lifts a lock.
    pub async fn reserved_succeeded(&self, account: &str, slot: ReservedSlot) {
        if self.failure_count(account).await > 0 {
            self.clear_window(account).await;
        } else {
            self.release(account, slot).await;
        }
    }

    /// Give back a reserved attempt that proved nothing. Only the window
    /// it was counted in, and never below 0.
    pub async fn release(&self, account: &str, slot: ReservedSlot) {
        if let Some(id) = slot.window {
            self.decrement(&self.window_counter_key(account, &id), &id)
                .await;
        }
    }

    /// Take one off `key`, undone below 0: an evicted or cleared counter
    /// would otherwise hand out an extra attempt.
    async fn decrement(&self, key: &str, window_id: &str) {
        let ttl = Some(self.window_left(window_id));
        if let Ok(n) = self.cache().decr(key, 1, ttl).await {
            if n < 0 {
                let _ = self.cache().incr(key, 1, ttl).await;
            }
        }
    }

    /// Failures [`Self::reserved_failed`] counted in the current window.
    async fn failure_count(&self, account: &str) -> u32 {
        let Ok(Some(id)) = self.window(account, false).await else {
            return 0;
        };
        self.read_count(&self.window_failures_key(account, &id))
            .await
    }

    async fn read_count(&self, key: &str) -> u32 {
        self.cache()
            .get(key)
            .await
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }

    /// `Ok(None)` when no window could be opened. The counter expires with
    /// its window, even where `incr` resets the TTL on every call.
    async fn count_failure(&self, account: &str) -> Result<Option<i64>, CacheError> {
        let Some(id) = self.window(account, true).await? else {
            return Ok(None);
        };
        let key = self.window_counter_key(account, &id);
        self.cache()
            .incr(&key, 1, Some(self.window_left(&id)))
            .await
            .map(Some)
    }

    /// Drop the current window and its counters.
    async fn clear_window(&self, account: &str) {
        if let Ok(Some(id)) = self.window(account, false).await {
            let _ = self
                .cache()
                .delete(&self.window_counter_key(account, &id))
                .await;
            let _ = self
                .cache()
                .delete(&self.window_failures_key(account, &id))
                .await;
            let _ = self
                .cache()
                .delete(&self.window_codes_key(account, &id))
                .await;
        }
        let _ = self.cache().delete(&self.window_key(account)).await;
    }

    /// Clear the failure counter and any active lock. Call on successful
    /// authentication.
    pub async fn clear(&self, account: &str) {
        self.clear_window(account).await;
        let _ = self.cache().delete(&self.lock_key(account)).await;
    }

    /// The key prefixes holding the counters and locks of every account
    /// starting with `prefix`, in [`Self::cache`].
    #[cfg(feature = "tenancy")]
    pub(crate) fn account_prefixes(&self, prefix: &str) -> [String; 5] {
        ["attempts", "failures", "codes", "window", "locked"]
            .map(|kind| format!("{}{kind}:{prefix}", self.key_prefix))
    }

    /// The cache the counters and locks live in.
    pub(crate) fn cache(&self) -> &Arc<dyn Cache> {
        self.cache.get_or_init(cache::shared_or_local)
    }

    /// Attempts counted in the current window: failures, plus reserved
    /// attempts not yet reported. 0 when absent.
    pub async fn attempt_count(&self, account: &str) -> u32 {
        let Ok(Some(key)) = self.counter_key(account, false).await else {
            return 0;
        };
        self.read_count(&key).await
    }

    /// Force-lock an account (e.g. by an admin action).
    pub async fn force_lock(&self, account: &str) {
        self.lock(account).await;
    }

    /// Lock `account` until its stored end. `false`, and a log line, when the
    /// cache did not take the lock.
    async fn lock(&self, account: &str) -> bool {
        let lasts = i64::try_from(self.lockout_duration.as_millis()).unwrap_or(i64::MAX);
        let end = Utc::now().timestamp_millis().saturating_add(lasts);
        let (key, end) = (self.lock_key(account), end.to_string());
        let ttl = Some(self.lockout_duration);
        match self.cache().set(&key, &end, ttl).await {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(target: "rustango::account_lockout", account, error = %e, "account NOT locked: the lock could not be stored; its failures stay counted");
                false
            }
        }
    }

    /// Lock `account`, then start from zero, so one more failure once the lock
    /// ends does not lock again at once. A lock not stored keeps the failures.
    async fn lock_and_reset(&self, account: &str) {
        if self.lock(account).await {
            self.clear_window(account).await;
        }
    }

    /// How long `account` stays locked; zero when it is not.
    #[cfg(feature = "admin")]
    pub(crate) async fn lock_left(&self, account: &str) -> Duration {
        let Ok(Some(stored)) = self.cache().get(&self.lock_key(account)).await else {
            return Duration::ZERO;
        };
        match stored.parse::<i64>() {
            // `1` is a lock of an older release, which stored no end.
            Ok(end) if end > 1 => {
                let left = end.saturating_sub(Utc::now().timestamp_millis());
                Duration::from_millis(u64::try_from(left).unwrap_or(0)).min(self.lockout_duration)
            }
            _ => self.lockout_duration,
        }
    }

    // Resolved-user variants. Their `uid:` keys are not an isolation
    // barrier: a caller who passes the literal name `uid:42` to
    // `record_failure` still hits the same key.

    /// [`Self::record_failure`] for a resolved user. Prefer this in
    /// production: an attacker cannot lock out a name of their choosing.
    pub async fn record_failure_for(&self, user: &UserAccount) -> u32 {
        self.record_failure(&user.key()).await
    }

    /// [`Self::is_locked`] for a resolved user.
    pub async fn is_locked_for(&self, user: &UserAccount) -> bool {
        self.is_locked(&user.key()).await
    }

    /// [`Self::clear`] for a resolved user.
    pub async fn clear_for(&self, user: &UserAccount) {
        self.clear(&user.key()).await
    }

    /// The counter key of the account's current window. `open` starts a
    /// window when there is none. The window key's TTL is set once, by
    /// `add`, so it is fixed on every backend; `incr`'s is not.
    async fn counter_key(&self, account: &str, open: bool) -> Result<Option<String>, CacheError> {
        Ok(self
            .window(account, open)
            .await?
            .map(|id| self.window_counter_key(account, &id)))
    }

    /// The id (start time in µs) of the account's current window.
    async fn window(&self, account: &str, open: bool) -> Result<Option<String>, CacheError> {
        let window_key = self.window_key(account);
        // Read first: the window is usually open already.
        for _ in 0..2 {
            if let Some(id) = self.cache().get(&window_key).await? {
                return Ok(Some(id));
            }
            if !open {
                break;
            }
            let id = Utc::now().timestamp_micros().to_string();
            if self
                .cache()
                .add(&window_key, &id, Some(self.counter_ttl))
                .await?
            {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Time left in the window that started at `window_id`, at least 1ms.
    fn window_left(&self, window_id: &str) -> Duration {
        let started = window_id.parse::<i64>().unwrap_or(i64::MAX);
        let elapsed = Utc::now().timestamp_micros().saturating_sub(started);
        let elapsed = Duration::from_micros(u64::try_from(elapsed).unwrap_or(0));
        self.counter_ttl
            .saturating_sub(elapsed)
            .max(Duration::from_millis(1))
    }

    fn window_counter_key(&self, account: &str, window_id: &str) -> String {
        format!("{}attempts:{account}:{window_id}", self.key_prefix)
    }

    fn window_failures_key(&self, account: &str, window_id: &str) -> String {
        format!("{}failures:{account}:{window_id}", self.key_prefix)
    }

    /// Failures in the window that wrong second-factor codes made.
    fn window_codes_key(&self, account: &str, window_id: &str) -> String {
        format!("{}codes:{account}:{window_id}", self.key_prefix)
    }

    fn window_key(&self, account: &str) -> String {
        format!("{}window:{account}", self.key_prefix)
    }

    fn lock_key(&self, account: &str) -> String {
        format!("{}locked:{}", self.key_prefix, account)
    }
}

/// Process-wide default lockout, lazily initialized to an in-memory
/// tracker with the default policy (5 attempts → 15-min lock).
static SHARED_LOCKOUT: BootSlot<Lockout> = BootSlot::new();

/// The built-in login flows (admin, operator, tenant, JWT API) use
/// this, so per-account brute-force protection is on by default with
/// no wiring.
///
/// It counts in the app's shared cache ([`crate::cache::configure_shared`]
/// or `[cache] backend = "redis"`), else in process memory, where N
/// replicas give an attacker N times the attempts; boot warns then.
/// [`configure_shared`] installs another policy or cache.
#[must_use]
pub fn shared() -> &'static Lockout {
    SHARED_LOCKOUT.get(Lockout::on_shared_cache)
}

// Boot checks the default lockout even before the first login builds it.
#[cfg(feature = "admin")]
inventory::submit! {
    crate::cache::WeakStoreProbe {
        store: crate::cache::SecurityStore::AccountLockout,
        weakness: || crate::cache::Weakness::of(shared().cache().as_ref()),
    }
}

/// Set once a router with a login route that counts on [`shared`] is built.
#[cfg(feature = "admin")]
static LOGIN_MOUNTED: AtomicBool = AtomicBool::new(false);

/// Record that this process mounts a login route that uses [`shared`].
#[cfg(feature = "admin")]
pub(crate) fn mark_login_mounted() {
    LOGIN_MOUNTED.store(true, atomic::Ordering::Relaxed);
}

/// Refuse to serve logins on the prod tier when the [`shared`] lockout
/// counts per process or stores nothing.
#[cfg(feature = "admin")]
#[cfg_attr(not(any(feature = "manage", feature = "tenancy")), allow(dead_code))]
pub(crate) fn require_shared_on(tier: &Tier) -> Result<(), WeakStore> {
    crate::weak_store::require_shared(
        crate::weak_store::SecurityStore::AccountLockout,
        shared().cache().as_ref(),
        tier,
    )
}

/// [`require_shared_on`], only when a login route has been mounted: an app
/// with no login never counts a failed attempt.
#[cfg(feature = "admin")]
#[cfg_attr(not(feature = "manage"), allow(dead_code))]
pub(crate) fn require_shared_if_mounted(tier: &Tier) -> Result<(), WeakStore> {
    if LOGIN_MOUNTED.load(atomic::Ordering::Relaxed) {
        require_shared_on(tier)?;
    }
    Ok(())
}

/// Install the process-wide [`shared`] lockout at boot, to back it with a
/// shared cache or a different policy. It replaces the default and the
/// one built from `[auth]` settings; `false` if an earlier call won.
pub fn configure_shared(lockout: Lockout) -> bool {
    SHARED_LOCKOUT.set_explicit(lockout)
}

/// A lockout on a cache that drops writes.
pub(crate) const NULL_STORE_WARNING: &str =
    "account lockout uses a cache that stores nothing (`NullCache`), so no account ever locks; \
     back it with a Redis, database or in-memory cache";

/// A lock that ends the moment it starts.
pub(crate) const ZERO_DURATION_WARNING: &str =
    "`[auth] lockout_duration_secs = 0`: an account lock ends at once, so no account ever locks; \
     set a duration above 0";

/// `check --deploy` can't run the app's startup code, so it only advises.
pub(crate) const CHECK_DEPLOY_NOTE: &str =
    "account lockout: unless your app sets `[cache] backend = \"redis\"` or calls \
     `cache::configure_shared(cache)` with a Redis or database cache, each replica counts \
     its own failed logins";

/// The `[auth]` settings lockout; `false` if app code already set one.
// Only `manage` applies settings.
#[cfg(all(feature = "config", feature = "manage"))]
pub(crate) fn configure_from_settings(lockout: Lockout) -> bool {
    SHARED_LOCKOUT.set_from_settings(lockout)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "sqlite")]
    use crate::cache::DatabaseCache;
    use crate::cache::InMemoryCache;
    #[cfg(feature = "admin")]
    use crate::cache::Weakness;
    #[cfg(feature = "sqlite")]
    use crate::sql::Pool;
    use std::sync::atomic;

    fn lockout(max: u32) -> Lockout {
        let cache: Arc<dyn Cache> = Arc::new(InMemoryCache::new());
        Lockout::new(cache)
            .max_attempts(max)
            .lockout_duration(Duration::from_secs(60))
    }

    /// The default lockout counts in the app's shared cache, so replicas share it.
    #[tokio::test]
    async fn the_default_lockout_counts_in_the_shared_cache() {
        let shared: Arc<dyn Cache> = Arc::new(crate::cache::testing::SharedMemory::default());
        cache::with_test_shared(Some(shared), async {
            let a = Lockout::on_shared_cache().max_attempts(2);
            let b = Lockout::on_shared_cache().max_attempts(2);
            assert!(!a.is_process_local());
            a.record_failure("alice").await;
            b.record_failure("alice").await;
            assert!(a.is_locked("alice").await, "replicas count apart");
        })
        .await;
        cache::with_test_shared(None, async {
            assert!(Lockout::on_shared_cache().is_process_local());
        })
        .await;
    }

    #[tokio::test]
    async fn fresh_account_not_locked() {
        let l = lockout(5);
        assert!(!l.is_locked("alice").await);
        assert_eq!(l.attempt_count("alice").await, 0);
    }

    #[tokio::test]
    async fn record_failure_increments_count() {
        let l = lockout(5);
        assert_eq!(l.record_failure("alice").await, 1);
        assert_eq!(l.record_failure("alice").await, 2);
        assert_eq!(l.attempt_count("alice").await, 2);
        assert!(!l.is_locked("alice").await);
    }

    #[tokio::test]
    async fn locks_at_threshold() {
        let l = lockout(3);
        for _ in 0..2 {
            l.record_failure("alice").await;
        }
        assert!(!l.is_locked("alice").await);
        l.record_failure("alice").await;
        assert!(l.is_locked("alice").await);
    }

    /// Reservations count before the verify, so a burst stops at
    /// the limit and the last failure locks.
    #[tokio::test]
    async fn reserve_caps_a_burst_and_failures_lock() {
        let l = lockout(3);
        let mut slots = Vec::new();
        for _ in 0..10 {
            match l.reserve("bob").await {
                Reservation::Counted(s) => slots.push(s),
                r => assert!(matches!(r, Reservation::Full), "{r:?}"),
            }
        }
        assert_eq!(slots.len(), 3);
        for s in slots {
            assert!(!l.is_locked("bob").await);
            l.reserved_failed("bob", s).await;
        }
        assert!(l.is_locked("bob").await);
        assert!(matches!(l.reserve("bob").await, Reservation::Locked));
    }

    fn counted(r: Reservation) -> ReservedSlot {
        match r {
            Reservation::Counted(s) => s,
            r => panic!("not counted: {r:?}"),
        }
    }

    #[tokio::test]
    async fn release_gives_the_reservation_back() {
        let l = lockout(1);
        for _ in 0..5 {
            let s = counted(l.reserve("carol").await);
            l.release("carol", s).await;
        }
        assert_eq!(l.attempt_count("carol").await, 0);
    }

    /// A slot from a cleared window is not refunded
    /// into the next one, so the count never drops below what it holds.
    #[tokio::test]
    async fn release_into_a_cleared_window_gives_nothing_extra() {
        let l = lockout(2);
        let old = counted(l.reserve("dave").await);
        l.clear("dave").await;
        let new = counted(l.reserve("dave").await);
        l.release("dave", old).await;
        l.release("dave", new).await;
        let admitted = {
            let mut n = 0;
            for _ in 0..5 {
                if let Reservation::Counted(_held) = l.reserve("dave").await {
                    n += 1;
                }
            }
            n
        };
        assert_eq!(admitted, 2);
    }

    /// In-flight successes do not count toward the lock.
    #[tokio::test]
    async fn one_failure_among_reservations_does_not_lock() {
        let l = lockout(3);
        let slots: Vec<_> = (0..3).map(|_| l.reserve("erin")).collect();
        let mut slots = futures_util::future::join_all(slots)
            .await
            .into_iter()
            .map(counted);
        l.reserved_failed("erin", slots.next().unwrap()).await;
        assert!(!l.is_locked("erin").await);
        for s in slots {
            l.reserved_succeeded("erin", s).await;
        }
        assert_eq!(l.attempt_count("erin").await, 0);
    }

    #[tokio::test]
    async fn clear_resets_counter_and_lock() {
        let l = lockout(2);
        l.record_failure("alice").await;
        l.record_failure("alice").await;
        assert!(l.is_locked("alice").await);
        l.clear("alice").await;
        assert!(!l.is_locked("alice").await);
        assert_eq!(l.attempt_count("alice").await, 0);
    }

    #[tokio::test]
    async fn force_lock_works_without_failures() {
        let l = lockout(5);
        l.force_lock("alice").await;
        assert!(l.is_locked("alice").await);
    }

    #[tokio::test]
    async fn lockout_expires() {
        let cache: Arc<dyn Cache> = Arc::new(InMemoryCache::new());
        let l = Lockout::new(cache)
            .max_attempts(2)
            .lockout_duration(Duration::from_millis(100));
        l.record_failure("alice").await;
        l.record_failure("alice").await;
        assert!(l.is_locked("alice").await);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!l.is_locked("alice").await);
    }

    /// Failures while locked do not extend the lock, and after it ends
    /// the count starts again from zero.
    #[tokio::test]
    async fn failures_while_locked_do_not_relock() {
        let cache: Arc<dyn Cache> = Arc::new(InMemoryCache::new());
        let l = Lockout::new(cache)
            .max_attempts(2)
            .lockout_duration(Duration::from_millis(150));
        l.record_failure("alice").await;
        l.record_failure("alice").await;
        assert!(l.is_locked("alice").await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        l.record_failure("alice").await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(!l.is_locked("alice").await, "a failure extended the lock");
        l.record_failure("alice").await;
        assert!(!l.is_locked("alice").await, "one failure locked again");
    }

    /// An in-memory cache whose `set` fails while `down`.
    #[derive(Default)]
    struct FailingSets {
        inner: InMemoryCache,
        down: atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl Cache for FailingSets {
        async fn touch(&self, k: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
            self.inner.touch(k, ttl).await
        }
        async fn get(&self, k: &str) -> Result<Option<String>, CacheError> {
            self.inner.get(k).await
        }
        async fn set(&self, k: &str, v: &str, ttl: Option<Duration>) -> Result<(), CacheError> {
            if self.down.load(atomic::Ordering::SeqCst) {
                return Err(CacheError::Connection("away".into()));
            }
            self.inner.set(k, v, ttl).await
        }
        async fn delete(&self, k: &str) -> Result<(), CacheError> {
            self.inner.delete(k).await
        }
        async fn exists(&self, k: &str) -> Result<bool, CacheError> {
            self.inner.exists(k).await
        }
        async fn clear(&self) -> Result<(), CacheError> {
            self.inner.clear().await
        }
        async fn incr(&self, k: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
            self.inner.incr(k, by, ttl).await
        }
        async fn decr(&self, k: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
            self.inner.decr(k, by, ttl).await
        }
    }

    /// A lock the cache did not take keeps the failures, so the next one locks.
    #[tokio::test]
    async fn a_lock_not_stored_keeps_the_failures() {
        let cache = Arc::new(FailingSets::default());
        let l = Lockout::new(cache.clone()).max_attempts(2);
        l.record_failure("alice").await;
        cache.down.store(true, atomic::Ordering::SeqCst);
        l.record_failure("alice").await;
        assert!(!l.is_locked("alice").await);
        cache.down.store(false, atomic::Ordering::SeqCst);
        l.record_failure("alice").await;
        assert!(l.is_locked("alice").await, "the failures were forgotten");
    }

    /// The time a lock has left counts down; one of an older release says `1`.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn a_lock_knows_the_time_it_has_left() {
        let l = lockout(1);
        assert_eq!(l.lock_left("alice").await, Duration::ZERO);
        l.record_failure("alice").await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let left = l.lock_left("alice").await;
        assert!(left < Duration::from_secs(60) && left > Duration::from_secs(50));
        let old = l.lock_key("bob");
        l.cache().set(&old, "1", None).await.unwrap();
        assert_eq!(l.lock_left("bob").await, Duration::from_secs(60));
    }

    /// Three failures spaced 150ms apart never share one 200ms window, so
    /// they never lock. A counter whose TTL each failure refreshes does.
    async fn slow_failures_never_lock(cache: Arc<dyn Cache>) {
        let l = Lockout::new(cache)
            .max_attempts(3)
            .counter_ttl(Duration::from_millis(200));
        for _ in 0..6 {
            l.record_failure("alice").await;
            assert!(
                !l.is_locked("alice").await,
                "a failure extended the counter window"
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    #[tokio::test]
    async fn the_counter_window_is_fixed_in_memory() {
        slow_failures_never_lock(Arc::new(InMemoryCache::new())).await;
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn the_counter_window_is_fixed_in_the_database_cache() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let cache = DatabaseCache::new(pool, "rustango_cache");
        cache.ensure_table().await.unwrap();
        slow_failures_never_lock(Arc::new(cache)).await;
    }

    /// On a cache whose `incr` resets the TTL, the counter must still
    /// expire with its window rather than linger past it.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn the_counter_expires_with_its_window() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let db = DatabaseCache::new(pool, "rustango_cache");
        db.ensure_table().await.unwrap();
        let cache: Arc<dyn Cache> = Arc::new(db);
        let l = Lockout::new(cache.clone())
            .max_attempts(10)
            .counter_ttl(Duration::from_millis(300));
        l.record_failure("alice").await;
        let id = cache.get("lockout:window:alice").await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        l.record_failure("alice").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let counter = format!("lockout:attempts:alice:{id}");
        assert_eq!(
            cache.get(&counter).await.unwrap(),
            None,
            "counter outlived its window"
        );
    }

    #[tokio::test]
    async fn separate_accounts_dont_share_state() {
        let l = lockout(2);
        l.record_failure("alice").await;
        l.record_failure("alice").await;
        assert!(l.is_locked("alice").await);
        assert!(!l.is_locked("bob").await);
        assert_eq!(l.attempt_count("bob").await, 0);
    }

    #[tokio::test]
    async fn key_prefix_isolates_namespaces() {
        let cache: Arc<dyn Cache> = Arc::new(InMemoryCache::new());
        let l1 = Lockout::new(cache.clone())
            .key_prefix("login:")
            .max_attempts(2);
        let l2 = Lockout::new(cache).key_prefix("mfa:").max_attempts(2);
        l1.record_failure("alice").await;
        l1.record_failure("alice").await;
        assert!(l1.is_locked("alice").await);
        assert!(
            !l2.is_locked("alice").await,
            "MFA namespace shouldn't be locked"
        );
    }

    #[tokio::test]
    async fn max_attempts_floors_at_1() {
        let l = lockout(0);
        l.record_failure("alice").await;
        assert!(
            l.is_locked("alice").await,
            "max_attempts(0) should be treated as 1"
        );
    }

    // ---- resolved-user variants ----

    fn uid(id: i64) -> UserAccount {
        UserAccount::Global(UserId::new(id))
    }

    #[tokio::test]
    async fn by_id_namespace_is_isolated_from_username() {
        // The global variant stamps the `uid:` prefix. Today a literal
        // username of `uid:42` produces the same key
        // (`lockout:window:uid:42`); this test pins the behaviour
        // and would catch a real isolation prefix being added later.
        let l = lockout(3);
        l.record_failure_for(&uid(42)).await;
        l.record_failure_for(&uid(42)).await;
        l.record_failure_for(&uid(42)).await;
        assert!(l.is_locked_for(&uid(42)).await);
        assert!(l.is_locked("uid:42").await);
    }

    #[tokio::test]
    async fn by_id_lifecycle_round_trips() {
        let l = lockout(3);
        assert!(!l.is_locked_for(&uid(99)).await);
        l.record_failure_for(&uid(99)).await;
        l.record_failure_for(&uid(99)).await;
        l.record_failure_for(&uid(99)).await;
        assert!(l.is_locked_for(&uid(99)).await);
        l.clear_for(&uid(99)).await;
        assert!(!l.is_locked_for(&uid(99)).await);
    }

    /// Ids repeat across tenants: a lock on user 5 in one leaves user 5
    /// in another, and the global user 5, open.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn the_same_user_id_locks_per_tenant() {
        use crate::core::tenant::TenantSlug;
        let in_org =
            |org, slug: &str| UserAccount::Tenant(TenantSlug::new(org, slug), UserId::new(5));
        let l = lockout(1);
        l.record_failure_for(&in_org(1, "a")).await;
        assert!(l.is_locked_for(&in_org(1, "a")).await);
        assert!(!l.is_locked_for(&in_org(2, "b")).await);
        assert!(!l.is_locked_for(&in_org(2, "a")).await, "a reused slug");
        assert!(!l.is_locked_for(&uid(5)).await);
        l.clear_for(&in_org(1, "a")).await;
        assert!(!l.is_locked_for(&in_org(1, "a")).await);
    }

    #[tokio::test]
    async fn scoped_keys_isolate_domains_and_tenants() {
        // The built-in login handlers use scoped string keys, so the
        // same numeric id in two domains or tenants never collides.
        let l = lockout(2);
        l.record_failure("tenant:acme:5").await;
        l.record_failure("tenant:acme:5").await;
        assert!(l.is_locked("tenant:acme:5").await);
        assert!(
            !l.is_locked("tenant:beta:5").await,
            "a different tenant's user 5 must be unaffected"
        );
        assert!(
            !l.is_locked("op:5").await,
            "the operator domain must be unaffected"
        );
        assert!(
            !l.is_locked("admin:5").await,
            "the bare-admin domain must be unaffected"
        );
    }

    #[tokio::test]
    async fn shared_default_is_usable() {
        // The process-global default exists and answers. Unique key so
        // parallel tests cannot disturb the assertion.
        assert!(!shared().is_locked("smoke:unique-unused-key").await);
    }

    /// Concurrent failed attempts must each count, or an attacker can
    /// out-run the threshold by guessing in parallel. With an atomic
    /// `incr`, 50 racing failures record exactly 50.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_failures_all_count() {
        let cache: Arc<dyn Cache> = Arc::new(InMemoryCache::new());
        let l = Arc::new(
            Lockout::new(cache)
                .max_attempts(1000) // don't lock; we're counting
                .counter_ttl(Duration::from_secs(60)),
        );
        let mut handles = Vec::new();
        for _ in 0..50 {
            let l = l.clone();
            handles.push(tokio::spawn(async move { l.record_failure("alice").await }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(
            l.attempt_count("alice").await,
            50,
            "lost-update race: concurrent failures did not all count",
        );
    }

    /// A lockout on `NullCache` never locks, so it must be flagged.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn a_null_cache_lockout_never_locks_and_is_flagged() {
        let l = Lockout::new(Arc::new(crate::cache::NullCache)).max_attempts(1);
        l.record_failure("alice").await;
        l.record_failure("alice").await;
        assert!(!l.is_locked("alice").await);
        let w = Weakness::of(l.cache().as_ref());
        assert_eq!(w, Some(Weakness::StoresNothing));
    }
}
