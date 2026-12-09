//! A [`JtiStore`] in the registry database, so a spent handoff token or an
//! ended impersonation stays spent across restarts and replicas.
//!
//! [`JtiStore`]: crate::auth::jti_store::JtiStore

use crate::auth::jti_store::{JtiFuture, JtiStore};
use crate::core::{Column, DeleteQuery, InsertQuery, Model as _};
use crate::sql::{ExistsPool as _, Pool};

/// One spent id; the row can go once `exp` has passed.
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "rustango_used_jti",
    app = "tenancy",
    access = "never",
    scope = "registry"
)]
#[non_exhaustive]
pub struct UsedJti {
    #[rustango(primary_key, max_length = 128)]
    #[rustango(help_text = "The spent token id.")]
    #[rustango(verbose_name = "Token id")]
    pub jti: String,
    #[rustango(index)]
    #[rustango(help_text = "When the token expires, as unix seconds; the row is pruned after.")]
    #[rustango(verbose_name = "Expires")]
    pub exp: i64,
}

impl UsedJti {
    /// A spent `jti` that can be pruned after `exp` (unix seconds).
    #[must_use]
    pub fn new(jti: impl Into<String>, exp: i64) -> Self {
        Self {
            jti: jti.into(),
            exp,
        }
    }
}

/// The framework's default spent-token store: [`DbJtiStore`] on `registry`.
pub(crate) fn default_store(registry: Pool) -> std::sync::Arc<dyn JtiStore> {
    std::sync::Arc::new(DbJtiStore::new(registry))
}

/// Longest id the column holds; a longer one is refused, not truncated.
const MAX_JTI_LEN: usize = 128;

fn column<C: Column>(_: C) -> &'static str {
    C::COLUMN
}

/// [`JtiStore`] over [`UsedJti`] rows. A read or write error counts as
/// "spent", so a database outage refuses tokens instead of replaying them.
#[derive(Clone)]
pub struct DbJtiStore {
    pool: Pool,
    /// Unix second of this store's last prune.
    last_prune: std::sync::Arc<std::sync::atomic::AtomicI64>,
    spent: Option<std::sync::Arc<SpentCache>>,
}

/// Spent ids this store has read, each until its row may be pruned. Only
/// "spent" is kept: a cached answer can refuse a token, never pass a revoked one.
struct SpentCache {
    capacity: usize,
    until: std::sync::Mutex<std::collections::HashMap<String, i64>>,
}

impl SpentCache {
    fn map(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, i64>> {
        self.until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn any(&self, keys: &[&str], now: i64) -> bool {
        let map = self.map();
        keys.iter().any(|k| map.get(*k).is_some_and(|&u| now < u))
    }

    /// When full, expired ids make room; a still-full cache skips the id.
    fn add(&self, key: String, until: i64, now: i64) {
        if until <= now {
            return;
        }
        let mut map = self.map();
        if map.len() >= self.capacity && !map.contains_key(&key) {
            map.retain(|_, u| now < *u);
            if map.len() >= self.capacity {
                return;
            }
        }
        map.insert(key, until);
    }
}

/// A row stays this long past `exp`, so a replica whose clock runs fast
/// never prunes one a slower replica still checks.
const PRUNE_MARGIN_SECS: i64 = 300;

/// Seconds between prunes: one range `DELETE` per write would take gap
/// locks that deadlock concurrent writers on MySQL.
const PRUNE_EVERY_SECS: i64 = 60;

impl DbJtiStore {
    /// A store on `pool`, the registry (or single) database.
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self {
            pool,
            last_prune: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(i64::MIN)),
            spent: None,
        }
    }

    /// Keep up to `capacity` ids read as spent in memory, so a revoked token
    /// presented again costs no query. A live answer is never cached.
    #[must_use]
    pub fn with_spent_cache(mut self, capacity: usize) -> Self {
        self.spent = Some(std::sync::Arc::new(SpentCache {
            capacity,
            until: std::sync::Mutex::default(),
        }));
        self
    }

    /// Whether any of `keys` is spent, in one lookup. With a cache, the cache
    /// first, then a lookup that also reads `exp`, so an id is kept only while
    /// its row may exist; without, the cheaper `EXISTS`.
    async fn spent(&self, keys: &[&str]) -> bool {
        if keys.is_empty() {
            return false;
        }
        let qs =
            UsedJti::objects().where_(UsedJti::jti.is_in(keys.iter().map(|k| (*k).to_owned())));
        let cache = self
            .spent
            .as_deref()
            .zip(crate::core::clock::unix_now_i64().ok());
        let found = match cache {
            None => qs.exists(&self.pool).await,
            Some((c, now)) if c.any(keys, now) => Ok(true),
            Some((c, now)) => qs.first(&self.pool).await.map(|row| {
                row.map(|r| c.add(r.jti, r.exp.saturating_add(PRUNE_MARGIN_SECS), now))
                    .is_some()
            }),
        };
        found.unwrap_or_else(|e| {
            tracing::error!(target: "rustango::tenancy", error = %e, "spent token lookup failed; refusing the token");
            true
        })
    }

    /// Drop rows expired more than [`PRUNE_MARGIN_SECS`] ago, at most once
    /// per [`PRUNE_EVERY_SECS`]. Pruning never decides whether an id is spent.
    async fn prune(&self) {
        use std::sync::atomic::Ordering;
        let Ok(now) = crate::core::clock::unix_now_i64() else {
            return;
        };
        let last = self.last_prune.load(Ordering::Relaxed);
        if now.saturating_sub(last) < PRUNE_EVERY_SECS
            || self
                .last_prune
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        let query = DeleteQuery {
            model: UsedJti::SCHEMA,
            where_clause: UsedJti::exp.lt(now - PRUNE_MARGIN_SECS).into(),
        };
        if let Err(e) = crate::sql::delete_pool(&query, &self.pool).await {
            tracing::warn!(target: "rustango::tenancy", error = %e, "could not prune spent token ids");
        }
    }
}

impl JtiStore for DbJtiStore {
    // Cost: one primary-key EXISTS on the registry per bearer or MCP request,
    // ~140 µs on local Postgres, ~13 µs on SQLite (bench `jti_store`). Only
    // "spent" may be cached (~120 ns a hit): a cached "not spent" would pass a revoked token.
    fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, bool> {
        Box::pin(async move { self.spent(&[jti]).await })
    }

    // One lookup for a token id and its family, not one per key.
    fn any_used<'a>(&'a self, jtis: &'a [&'a str]) -> JtiFuture<'a, bool> {
        Box::pin(self.spent(jtis))
    }

    fn mark_used<'a>(&'a self, jti: &'a str, exp_unix: i64) -> JtiFuture<'a, bool> {
        Box::pin(async move {
            if jti.len() > MAX_JTI_LEN {
                return false;
            }
            self.prune().await;
            let insert = InsertQuery::new(
                UsedJti::SCHEMA,
                vec![column(UsedJti::jti), column(UsedJti::exp)],
                vec![jti.to_owned().into(), exp_unix.into()],
            );
            crate::sql::insert_or_ignore(&insert, &self.pool)
                .await
                .unwrap_or_else(|e| {
                    tracing::error!(target: "rustango::tenancy", error = %e, "could not record a spent token id");
                    false
                })
        })
    }
}
