//! Stores that keep state in one process: which they are, and the one
//! tier check that refuses them on prod and lets them run elsewhere.

use crate::env::Tier;

/// A store whose backend may keep its state in one process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // each variant is used under some feature set
pub(crate) enum SecurityStore {
    AccountLockout,
    LoginThrottle,
    RateLimit,
    HmacNonce,
    JtiStore,
    Mailer,
}

impl SecurityStore {
    #[cfg_attr(not(feature = "cache"), allow(dead_code))]
    pub(crate) const ALL: [Self; 6] = [
        Self::AccountLockout,
        Self::LoginThrottle,
        Self::RateLimit,
        Self::HmacNonce,
        Self::JtiStore,
        Self::Mailer,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::AccountLockout => "account lockout",
            Self::LoginThrottle => "login per-IP and global limits",
            Self::RateLimit => "rate limiter",
            Self::HmacNonce => "HMAC nonce store",
            Self::JtiStore => "JWT revocation store",
            Self::Mailer => "mailer",
        }
    }
}

/// Why a store does not hold across replicas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Weakness {
    ProcessLocal,
    #[cfg_attr(not(feature = "cache"), allow(dead_code))]
    StoresNothing,
}

impl Weakness {
    pub(crate) fn of<B: Backing + ?Sized>(backing: &B) -> Option<Self> {
        backing.weakness()
    }
}

/// A backend that can say where it keeps its state.
pub(crate) trait Backing {
    fn weakness(&self) -> Option<Weakness>;
}

#[cfg(feature = "cache")]
impl Backing for dyn crate::cache::Cache + '_ {
    fn weakness(&self) -> Option<Weakness> {
        if self.stores_nothing() {
            Some(Weakness::StoresNothing)
        } else if self.is_process_local() {
            Some(Weakness::ProcessLocal)
        } else {
            None
        }
    }
}

impl Backing for dyn crate::auth::jti_store::JtiStore + '_ {
    fn weakness(&self) -> Option<Weakness> {
        self.is_process_local().then_some(Weakness::ProcessLocal)
    }
}

#[cfg(feature = "email")]
impl Backing for dyn crate::email::Mailer + '_ {
    fn weakness(&self) -> Option<Weakness> {
        self.is_process_local().then_some(Weakness::ProcessLocal)
    }
}

/// The one wording every weak store is logged and refused with.
pub(crate) fn weak_store_message(store: SecurityStore, weakness: Weakness) -> String {
    let name = store.name();
    match (store, weakness) {
        (SecurityStore::JtiStore, _) => format!(
            "{name} is in-memory: a revoked token still works on other replicas and after \
             a restart; leave the store unset to keep revocations in the registry, or use \
             `CacheJtiStore` on a shared cache"
        ),
        (SecurityStore::Mailer, _) => format!(
            "{name} keeps mail in this process (`console` or `memory`), so password-reset \
             links never leave the server; set `[mail] backend = \"smtp\"` or pass \
             `Cli::mailer`"
        ),
        (_, Weakness::ProcessLocal) => format!(
            "{name} counts in this process only, so each replica allows its own attempts; \
             install a shared cache with `[cache] backend = \"redis\"` or \
             `rustango::cache::configure_shared(cache)`"
        ),
        (_, Weakness::StoresNothing) => format!(
            "{name} uses a cache that stores nothing (`NullCache`), so it never counts; \
             use a Redis, database or in-memory cache"
        ),
    }
}

/// A store the prod tier refuses to start with.
#[cfg_attr(
    not(any(
        feature = "tenancy",
        all(feature = "manage", any(feature = "email", feature = "admin"))
    )),
    allow(dead_code)
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WeakStore {
    pub(crate) store: SecurityStore,
    pub(crate) weakness: Weakness,
}

impl std::fmt::Display for WeakStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the prod tier refuses to start: {}",
            weak_store_message(self.store, self.weakness)
        )
    }
}

impl std::error::Error for WeakStore {}

#[cfg_attr(
    not(any(
        feature = "tenancy",
        all(feature = "manage", any(feature = "email", feature = "admin"))
    )),
    allow(dead_code)
)]
/// Refuse `backing` on the prod tier when it keeps state in one process
/// or stores nothing; elsewhere it runs, and boot names it.
pub(crate) fn require_shared<B: Backing + ?Sized>(
    store: SecurityStore,
    backing: &B,
    tier: &Tier,
) -> Result<(), WeakStore> {
    let Some(weakness) = Weakness::of(backing) else {
        return Ok(());
    };
    if tier.is_prod() {
        return Err(WeakStore { store, weakness });
    }
    match store {
        // Console and in-memory mail are the dev defaults.
        SecurityStore::Mailer => {}
        #[cfg(feature = "cache")]
        _ => crate::cache::note_weak_store(store, weakness),
        #[cfg(not(feature = "cache"))]
        _ => tracing::warn!(
            target: "rustango::security_stores",
            store = store.name(),
            "{}",
            weak_store_message(store, weakness)
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prod refuses a store that keeps state in one process or none; dev runs it.
    #[cfg(feature = "cache")]
    #[test]
    fn prod_refuses_a_cache_that_does_not_share() {
        use crate::cache::{Cache, InMemoryCache, NullCache};
        let (prod, dev) = (Tier::new("production"), Tier::new("dev"));
        let local: &dyn Cache = &InMemoryCache::new();
        let null: &dyn Cache = &NullCache;
        let shared: &dyn Cache = &crate::cache::testing::SharedMemory::default();
        let lockout = SecurityStore::AccountLockout;
        assert_eq!(
            require_shared(lockout, local, &prod),
            Err(WeakStore {
                store: lockout,
                weakness: Weakness::ProcessLocal
            })
        );
        assert_eq!(
            require_shared(lockout, null, &prod).map_err(|e| e.weakness),
            Err(Weakness::StoresNothing)
        );
        assert_eq!(require_shared(lockout, shared, &prod), Ok(()));
        assert_eq!(require_shared(lockout, local, &dev), Ok(()));
        let msg = require_shared(lockout, local, &prod)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("prod tier refuses") && msg.contains("redis"),
            "{msg}"
        );
    }

    #[test]
    fn prod_refuses_an_in_memory_jti_store() {
        use crate::auth::jti_store::{InMemoryJtiStore, JtiStore};
        let store: &dyn JtiStore = &InMemoryJtiStore::new();
        let jti = SecurityStore::JtiStore;
        assert!(require_shared(jti, store, &Tier::new("prod")).is_err());
        assert_eq!(require_shared(jti, store, &Tier::new("staging")), Ok(()));
    }

    #[cfg(feature = "email")]
    #[test]
    fn prod_refuses_a_mailer_that_keeps_mail_in_the_process() {
        use crate::email::{ConsoleMailer, FileMailer, InMemoryMailer, Mailer, NullMailer};
        let prod = Tier::new("prod");
        let m = SecurityStore::Mailer;
        for local in [&ConsoleMailer as &dyn Mailer, &InMemoryMailer::new()] {
            assert!(require_shared(m, local, &prod).is_err());
            assert_eq!(require_shared(m, local, &Tier::new("dev")), Ok(()));
        }
        for sends in [&FileMailer::new("unused") as &dyn Mailer, &NullMailer] {
            assert_eq!(require_shared(m, sends, &prod), Ok(()));
        }
    }
}
