//! List changes over every process: a grant writes one event to its
//! tenant's `rustango_events` table, in the grant's own transaction, and
//! each process reads it for its open streams.
//!
//! Off until [`McpEvents::install`] (`Cli::mcp_events`): then nothing here
//! runs a query, and a change reaches the streams of its own process only.

use serde::{Deserialize, Serialize};

use crate::auth::signed_cookie::{
    tier_from_env, try_load_session_secret_for_tier, SessionSecret, SessionSecretError,
    TENANT_SESSION_KEY_PATH,
};
use crate::core::tenant::TenantSlug;
use crate::http::sse::{BusError, ClusterEventBus, EventScope, Recv, Subscription};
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

/// The keys in use, once installed.
struct Keys {
    current: SessionSecret,
    previous: Option<SessionSecret>,
}

static KEYS: crate::boot_slot::BootSlot<Option<Keys>> = crate::boot_slot::BootSlot::new();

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
    /// this. `false` if an earlier call won.
    ///
    /// # Errors
    /// On the prod tier, when no secret is given and
    /// `RUSTANGO_SESSION_SECRET` is missing or invalid.
    pub fn install(self) -> Result<bool, SessionSecretError> {
        let current = match self.secret {
            Some(secret) => secret,
            None => try_load_session_secret_for_tier(
                &tier_from_env(),
                std::path::Path::new(TENANT_SESSION_KEY_PATH),
            )?,
        };
        Ok(KEYS.set_explicit(Some(Keys {
            current,
            previous: self.previous,
        })))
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

/// Events buffered for a slow stream; past it the client is told to list again.
const CAPACITY: usize = 64;

/// `tenant`'s bus on its own database; `None` while the feature is off.
fn bus(pool: &Pool, tenant: &TenantSlug) -> Result<Option<Bus>, BusError> {
    let Some(keys) = KEYS.get(|| None) else {
        return Ok(None);
    };
    let scope = EventScope::tenant(tenant);
    let bus = Bus::table(pool, &scope, "mcp", "list_changed", CAPACITY, &keys.current)?;
    Ok(Some(match &keys.previous {
        Some(previous) => bus.previous_secret(previous),
        None => bus,
    }))
}

fn refused(e: BusError) -> ExecError {
    ExecError::Driver(sqlx::Error::Protocol(e.to_string()))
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
    if let Some(bus) = bus(pool, tenant).map_err(refused)? {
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
    _bus: Bus,
    sub: Subscription<ListChange>,
}

/// The feed for a stream of `tenant`; `None` while the feature is off.
pub(super) fn feed(pool: &Pool, tenant: &TenantSlug) -> Option<Feed> {
    match bus(pool, tenant) {
        Ok(bus) => bus.map(|bus| Feed {
            sub: bus.subscribe(()),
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
