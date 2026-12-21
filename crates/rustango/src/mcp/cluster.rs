//! List changes over every process: a grant writes one event to its
//! tenant's `rustango_events` table, in the grant's own transaction, and
//! each process reads it for its open streams.
//!
//! Off until [`McpEvents::install`] (`Cli::mcp_events`): then nothing here
//! runs a query, and a change reaches the streams of its own process only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use serde::{Deserialize, Serialize};

use crate::auth::signed_cookie::{
    tier_from_env, try_load_session_secret_for_tier, SessionSecret, SessionSecretError,
    TENANT_SESSION_KEY_PATH,
};
use crate::core::tenant::TenantSlug;
use crate::http::sse::{ClusterEventBus, EventChannel, EventScope, Recv, Subscription};
use crate::sql::{ExecError, Pool};

/// Send MCP list changes to the streams of every process, through each
/// tenant's `rustango_events` table (`migrate` creates it). Give it to
/// `Cli::mcp_events`, in the server's and the `manage` binary alike.
#[derive(Clone, Default)]
#[must_use = "give it to `Cli::mcp_events`, or call `install`"]
pub struct McpEvents {
    secret: Option<SessionSecret>,
    previous: Option<SessionSecret>,
}

/// Why `McpEvents` could not be turned on.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum McpEventsError {
    /// No usable `RUSTANGO_SESSION_SECRET` on the prod tier.
    #[error(transparent)]
    Secret(#[from] SessionSecretError),
    /// This process already runs with other secrets.
    #[error("McpEvents is already on in this process, with other secrets")]
    AlreadyInstalled,
}

/// The keys in use.
struct Keys {
    current: SessionSecret,
    previous: Option<SessionSecret>,
}

/// What was installed, and its keys once something needed them.
struct Installed {
    events: McpEvents,
    keys: OnceLock<Keys>,
}

static INSTALLED: crate::boot_slot::BootSlot<Option<Installed>> =
    crate::boot_slot::BootSlot::new();

impl Installed {
    fn keys(&self) -> Result<&Keys, SessionSecretError> {
        if let Some(keys) = self.keys.get() {
            return Ok(keys);
        }
        let current = match &self.events.secret {
            Some(secret) => secret.clone(),
            None => try_load_session_secret_for_tier(
                &tier_from_env(),
                std::path::Path::new(TENANT_SESSION_KEY_PATH),
            )?,
        };
        let previous = self.events.previous.clone();
        Ok(self.keys.get_or_init(|| Keys { current, previous }))
    }
}

impl McpEvents {
    /// Signed with `RUSTANGO_SESSION_SECRET`; off the prod tier, else with
    /// the dev key file in `./var/`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sign with `secret` instead. Every process needs the same one.
    pub fn secret(mut self, secret: SessionSecret) -> Self {
        self.secret = Some(secret);
        self
    }

    /// Also read events signed with `previous`, while every process moves to
    /// a new secret.
    pub fn previous_secret(mut self, previous: SessionSecret) -> Self {
        self.previous = Some(previous);
        self
    }

    /// Turn it on for this process, before the first request. `Cli` calls
    /// this. The same secrets again change nothing.
    ///
    /// # Errors
    /// [`McpEventsError::Secret`] on the prod tier, when no secret is given
    /// and `RUSTANGO_SESSION_SECRET` is missing or invalid;
    /// [`McpEventsError::AlreadyInstalled`] after a call with other secrets.
    pub fn install(self) -> Result<(), McpEventsError> {
        self.set()?.keys()?;
        Ok(())
    }

    /// [`Self::install`], reading the secret at the first change of a grant:
    /// `migrate` needs none.
    #[cfg(feature = "manage")]
    pub(crate) fn install_lazily(self) -> Result<(), McpEventsError> {
        self.set().map(drop)
    }

    fn set(self) -> Result<&'static Installed, McpEventsError> {
        INSTALLED.set_explicit(Some(Installed {
            events: self.clone(),
            keys: OnceLock::new(),
        }));
        let bytes = |s: &Option<SessionSecret>| s.as_ref().map(|s| s.key().to_vec());
        INSTALLED
            .get(|| None)
            .as_ref()
            .filter(|i| {
                bytes(&i.events.secret) == bytes(&self.secret)
                    && bytes(&i.events.previous) == bytes(&self.previous)
            })
            .ok_or(McpEventsError::AlreadyInstalled)
    }
}

/// What changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    /// An agent's grants: its tools, prompts and resources.
    Grants,
    /// A skill's tools.
    Tools,
}

impl Kind {
    /// The notifications a client gets for it.
    fn methods(self) -> &'static [&'static str] {
        match self {
            Self::Grants => &[
                super::notifications::TOOLS_CHANGED,
                super::notifications::PROMPTS_CHANGED,
                super::notifications::RESOURCES_CHANGED,
            ],
            Self::Tools => &[super::notifications::TOOLS_CHANGED],
        }
    }
}

/// All an event holds: the client lists again under its own token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ListChange {
    /// One agent, or `None` for the whole tenant.
    agent: Option<i64>,
    kind: Kind,
}

type Bus = ClusterEventBus<(), ListChange>;

/// `tenant`'s bus on its own database.
fn bus(installed: &Installed, pool: &Pool, tenant: &TenantSlug) -> Result<Bus, ExecError> {
    let refused =
        |e: &dyn std::fmt::Display| ExecError::Driver(sqlx::Error::Protocol(e.to_string()));
    let keys = installed.keys().map_err(|e| refused(&e))?;
    let scope = EventScope::tenant("mcp", tenant);
    let mut channel = EventChannel::new(scope, "list_changed", &keys.current);
    if let Some(previous) = &keys.previous {
        channel = channel.previous_secret(previous);
    }
    Bus::table(pool, channel).map_err(|e| refused(&e))
}

/// The bus every open stream of one tenant shares, by table and tenant.
type Shared = HashMap<(u64, String), Weak<Bus>>;

fn shared_bus(
    installed: &Installed,
    pool: &Pool,
    tenant: &TenantSlug,
) -> Result<Arc<Bus>, ExecError> {
    static SHARED: OnceLock<Mutex<Shared>> = OnceLock::new();
    let mut shared = SHARED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    shared.retain(|_, bus| bus.strong_count() > 0);
    let key = (pool.scope_key(), tenant.namespace().to_string());
    if let Some(bus) = shared.get(&key).and_then(Weak::upgrade) {
        return Ok(bus);
    }
    let bus = Arc::new(bus(installed, pool, tenant)?);
    shared.insert(key, Arc::downgrade(&bus));
    Ok(bus)
}

/// Tell `agent`, or everyone in `tenant`, that `kind` changed. Call it in
/// the change's `atomic` block: the news commits or rolls back with it.
///
/// # Errors
/// The event's insert failing; the change must then fail too.
pub(crate) async fn changed(
    pool: &Pool,
    tenant: &TenantSlug,
    agent: Option<i64>,
    kind: Kind,
) -> Result<(), ExecError> {
    if let Some(installed) = INSTALLED.get(|| None) {
        let bus = bus(installed, pool, tenant)?;
        return bus.publish_in_block(&(), &ListChange { agent, kind }).await;
    }
    let tenant = tenant.clone();
    crate::sql::after_commit_on(pool, move || {
        for method in kind.methods() {
            super::notifications::notify(&tenant, agent, method);
        }
    });
    Ok(())
}

/// One stream's feed of its tenant's list changes.
pub(super) struct Feed {
    /// Held: the table is polled while a subscribed bus lives.
    _bus: Arc<Bus>,
    sub: Subscription<ListChange>,
}

/// The feed for a stream of `tenant`; `None` while the feature is off.
pub(super) fn feed(pool: &Pool, tenant: &TenantSlug) -> Option<Feed> {
    let installed = INSTALLED.get(|| None).as_ref()?;
    match shared_bus(installed, pool, tenant) {
        Ok(bus) => Some(Feed {
            sub: bus.subscribe_on(Some(pool), ()),
            _bus: bus,
        }),
        Err(error) => {
            tracing::warn!(target: "rustango::mcp", %error, "no list changes from other processes");
            None
        }
    }
}

/// The notifications `agent` gets for the next change it may see. Never
/// returns while the feature is off.
pub(super) async fn next(feed: &mut Option<Feed>, agent: i64) -> &'static [&'static str] {
    while let Some(f) = feed {
        match f.sub.recv().await {
            Some(Recv::Event(c)) if c.agent.map_or(true, |a| a == agent) => {
                return c.kind.methods()
            }
            Some(Recv::Event(_)) => {}
            // Some were missed: list everything again.
            Some(_) => return Kind::Grants.methods(),
            None => *feed = None,
        }
    }
    std::future::pending().await
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;

    /// A tenant's streams share one bus; another tenant, or the same tenant
    /// after its last stream closed, gets its own.
    #[tokio::test]
    async fn streams_of_a_tenant_share_one_bus() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let installed = Installed {
            events: McpEvents::new().secret(SessionSecret::from_bytes(vec![1; 32])),
            keys: OnceLock::new(),
        };
        let (acme, beta) = (TenantSlug::new(1, "acme"), TenantSlug::new(2, "beta"));
        let bus = |t: &TenantSlug| shared_bus(&installed, &pool, t).unwrap();
        let (one, two, other) = (bus(&acme), bus(&acme), bus(&beta));
        assert!(Arc::ptr_eq(&one, &two));
        assert!(!Arc::ptr_eq(&one, &other));
        let gone = Arc::downgrade(&one);
        drop((one, two));
        assert!(gone.upgrade().is_none(), "kept with no stream");
        let _again = bus(&acme);
    }
}
