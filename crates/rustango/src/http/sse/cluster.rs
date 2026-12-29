//! [`ClusterEventBus`]: a [`KeyedEventBus`] across processes, over
//! PostgreSQL `LISTEN`/`NOTIFY` or a table any database polls.

use std::hash::Hash;
use std::sync::Arc;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::sync::watch;

use super::{KeyedEventBus, Subscription};
use crate::auth::signed_cookie::SessionSecret;
use crate::sql::Pool;

mod table;
pub use table::ensure_events_table;

/// The largest payload, in bytes: PostgreSQL's `NOTIFY` limit, for both transports.
const MAX_PAYLOAD: usize = 7999;

/// Why a [`ClusterEventBus`] call failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BusError {
    #[error("`connect_postgres` needs a PostgreSQL pool; use `table`")]
    NotPostgres,
    /// A bad channel or app name.
    #[error("invalid name `{0}`: 1 to 63 bytes, no NUL")]
    Channel(String),
    #[error("event of {0} bytes is over the {MAX_PAYLOAD}-byte limit")]
    TooLarge(usize),
    #[error("event encoding: {0}")]
    Encode(String),
    #[error("database: {0}")]
    Db(String),
    /// `run-workers` writes the tenants' databases only.
    #[error("`rustango_events` in the tenant registry: workers use only the tenants' databases")]
    InRegistry,
}

/// Whose events a bus carries: one tenant's or the whole app's, and which
/// app's. It goes into the wire channel and the MAC, so two scopes never meet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventScope {
    whose: String,
    app: String,
}

impl EventScope {
    /// Events of the whole app `app`.
    #[must_use]
    pub fn global(app: &str) -> Self {
        Self {
            whose: "global".to_owned(),
            app: app.to_owned(),
        }
    }

    /// Events of one tenant in `app`: the namespace holds the org id, so a
    /// reused slug is a new scope.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant(app: &str, tenant: &crate::core::tenant::TenantSlug) -> Self {
        Self {
            whose: format!("tenant:{}", tenant.namespace()),
            app: app.to_owned(),
        }
    }
}

/// What a [`ClusterEventBus`] listens to and signs with. Every process passes
/// the same scope, name and secret.
///
/// ```
/// use rustango::auth::signed_cookie::SessionSecret;
/// use rustango::http::sse::{EventChannel, EventScope};
/// let secret = SessionSecret::from_bytes(vec![7; 32]);
/// let orders = EventChannel::new(EventScope::global("shop"), "orders", &secret).capacity(100);
/// # drop(orders);
/// ```
#[derive(Clone)]
#[must_use]
pub struct EventChannel {
    scope: EventScope,
    name: String,
    capacity: usize,
    secret: SessionSecret,
    previous: Option<SessionSecret>,
}

impl EventChannel {
    /// Channel `name` of `scope`, with room for 64 waiting events per key.
    pub fn new(scope: EventScope, name: impl Into<String>, secret: &SessionSecret) -> Self {
        Self {
            scope,
            name: name.into(),
            capacity: 64,
            secret: secret.clone(),
            previous: None,
        }
    }

    /// Events a slow subscriber may fall behind before it gets
    /// [`Recv::Resync`](super::Recv::Resync).
    pub fn capacity(mut self, events: usize) -> Self {
        self.capacity = events;
        self
    }

    /// Also read events sent under `previous`, while every process moves to a
    /// new secret.
    pub fn previous_secret(mut self, previous: &SessionSecret) -> Self {
        self.previous = Some(previous.clone());
        self
    }

    /// The scope as it goes into the wire channel, on `transport`.
    fn scope_on(&self, transport: &str) -> Result<String, BusError> {
        check_name(&self.name)?;
        check_name(&self.scope.app)?;
        Ok(format!(
            "{transport}\0{}\0{}",
            self.scope.whose, self.scope.app
        ))
    }
}

fn db(e: crate::sql::ExecError) -> BusError {
    BusError::Db(e.to_string())
}

/// A [`KeyedEventBus`] across processes: [`Self::publish`] reaches the
/// subscribers of the key in every process on the same channel, the
/// publisher's included.
///
/// Two transports:
///
/// - [`Self::connect_postgres`]: PostgreSQL `LISTEN`/`NOTIFY`. Inside an `atomic`
///   block an event is sent at the commit. After a lost connection every
///   subscriber gets [`Recv::Resync`](super::Recv::Resync).
/// - [`Self::table`]: rows in `rustango_events`, on any database, polled
///   once a second while this process has a subscriber. Inside an `atomic`
///   block the row commits with the block.
///
/// The wire channel is an HMAC of the name and its scope under a shared
/// secret, so SQL that cannot read the secret can neither listen in nor
/// inject. Whoever can read the events table can read payloads: send ids,
/// not secrets.
pub struct ClusterEventBus<K, T> {
    local: KeyedEventBus<K, T>,
    channel: Arc<str>,
    resync: watch::Receiver<u64>,
    transport: Transport,
}

/// The old name, from when PostgreSQL was the only transport.
pub type PgEventBus<K, T> = ClusterEventBus<K, T>;

#[derive(Clone)]
enum Transport {
    /// The task is held so the listener stops with the last clone.
    #[cfg(feature = "postgres")]
    Listen(Pool, #[allow(dead_code)] Arc<AbortOnDrop>),
    Table(Arc<table::Link>),
}

impl<K, T> Clone for ClusterEventBus<K, T> {
    fn clone(&self) -> Self {
        Self {
            local: self.local.clone(),
            channel: self.channel.clone(),
            resync: self.resync.clone(),
            transport: self.transport.clone(),
        }
    }
}

#[cfg(feature = "postgres")]
struct AbortOnDrop(tokio::task::JoinHandle<()>);

#[cfg(feature = "postgres")]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Serialize)]
struct Outgoing<'a, K, T> {
    k: &'a K,
    e: &'a T,
}

#[derive(Deserialize)]
struct Incoming<K, T> {
    k: K,
    e: T,
}

/// One wire payload.
fn encode<K: Serialize, T: Serialize>(key: &K, event: &T) -> Result<String, BusError> {
    let out = Outgoing { k: key, e: event };
    let payload = serde_json::to_string(&out).map_err(|e| BusError::Encode(e.to_string()))?;
    if payload.len() > MAX_PAYLOAD {
        return Err(BusError::TooLarge(payload.len()));
    }
    Ok(payload)
}

/// The wire channel for `name` on `scope`.
fn wire_channel(secret: &SessionSecret, scope: &str, name: &str) -> String {
    let mac = crate::auth::signed_cookie::sign_tagged(
        secret,
        b"rustango.event-bus.v1",
        format!("{scope}\0{name}").as_bytes(),
    );
    format!("rgo_ev_{}", &crate::hex::hex_encode(&mac)[..40])
}

fn check_name(name: &str) -> Result<(), BusError> {
    if name.is_empty() || name.len() > 63 || name.contains('\0') {
        return Err(BusError::Channel(name.to_owned()));
    }
    Ok(())
}

/// Decode one wire payload into `local`'s key.
fn deliver<K, T>(local: &KeyedEventBus<K, T>, channel: &str, payload: &str)
where
    K: DeserializeOwned + Eq + Hash + Clone + Send + Sync + 'static,
    T: DeserializeOwned + Clone + Send + 'static,
{
    match serde_json::from_str::<Incoming<K, T>>(payload) {
        Ok(msg) => {
            local.send(&msg.k, msg.e);
        }
        Err(e) => {
            tracing::warn!(target: "rustango::sse", channel, error = %e, "undecodable event; dropped")
        }
    }
}

impl<K, T> ClusterEventBus<K, T>
where
    K: Serialize + DeserializeOwned + Eq + Hash + Clone + Send + Sync + 'static,
    T: Serialize + DeserializeOwned + Clone + Send + 'static,
{
    /// A bus over PostgreSQL's `LISTEN`/`NOTIFY`, delivering from now on. It
    /// keeps one connection open. On another database use [`Self::table`].
    ///
    /// # Errors
    /// [`BusError::NotPostgres`], [`BusError::Channel`], or the
    /// connection failing.
    #[cfg(feature = "postgres")]
    pub async fn connect_postgres(pool: &Pool, channel: EventChannel) -> Result<Self, BusError> {
        let pg = pool.as_postgres().ok_or(BusError::NotPostgres)?.clone();
        let scope = channel.scope_on(&Pool::pg_schema_scope(&pg))?;
        let wire = |secret| wire_channel(secret, &scope, &channel.name);
        let mut wires = vec![wire(&channel.secret)];
        wires.extend(channel.previous.as_ref().map(wire));
        let listener = crate::serve_core::on_main(listen::listen(&pg, &wires)).await?;
        let local = KeyedEventBus::new(channel.capacity);
        let (bump, resync) = watch::channel(0);
        let channel = wires[0].as_str().into();
        let feed = listen::feed::<K, T>(pg, wires, local.clone(), bump, listener);
        Ok(Self {
            local,
            channel,
            resync,
            transport: Transport::Listen(
                pool.clone(),
                Arc::new(AbortOnDrop(crate::serve_core::spawn_on_main(feed))),
            ),
        })
    }

    /// A bus over the `rustango_events` table on `pool`, on any database.
    /// Nothing is read until the first [`Self::subscribe`]; `migrate` creates
    /// the table (`manage createeventstable` without it).
    ///
    /// # Errors
    /// [`BusError::Channel`] for an app or channel name that is empty or over
    /// 63 bytes.
    pub fn table(pool: &Pool, channel: EventChannel) -> Result<Self, BusError> {
        let scope = channel.scope_on("table")?;
        let wire = wire_channel(&channel.secret, &scope, &channel.name);
        let local = KeyedEventBus::new(channel.capacity);
        let (bump, resync) = watch::channel(0);
        let route = Arc::new(table::LocalRoute {
            local: local.clone(),
            bump,
            channel: wire.clone(),
        });
        let link = table::Link::new(pool, scope, &channel.name, channel.secret, route);
        if let Some(previous) = channel.previous {
            link.accept_previous(previous);
        }
        Ok(Self {
            local,
            channel: wire.into(),
            resync,
            transport: Transport::Table(link),
        })
    }

    /// The channel name on the wire.
    #[must_use]
    pub fn wire_channel(&self) -> &str {
        &self.channel
    }

    /// Send `event` to `key`'s subscribers in every process. Inside an
    /// `atomic` block on this pool it goes out with the commit, and not at
    /// all on a rollback.
    ///
    /// # Errors
    /// [`BusError::TooLarge`] past 7999 bytes, or the database failing.
    pub async fn publish(&self, key: &K, event: &T) -> Result<(), BusError> {
        let payload = encode(key, event)?;
        self.allowed().await?;
        self.send(&payload).await.map_err(db)
    }

    /// A worker's table must not be the registry's.
    async fn allowed(&self) -> Result<(), BusError> {
        match &self.transport {
            #[cfg(feature = "postgres")]
            Transport::Listen(..) => Ok(()),
            Transport::Table(link) => refuse_registry(link.pool()).await,
        }
    }

    /// [`Self::publish`] that keeps the driver's error, for an `atomic`
    /// block that decides by it whether to run again.
    #[cfg(feature = "mcp")]
    pub(crate) async fn publish_in_block(
        &self,
        key: &K,
        event: &T,
    ) -> Result<(), crate::sql::ExecError> {
        let refused =
            |e: BusError| crate::sql::ExecError::Driver(sqlx::Error::Protocol(e.to_string()));
        let payload = encode(key, event).map_err(refused)?;
        self.allowed().await.map_err(refused)?;
        self.send(&payload).await
    }

    async fn send(&self, payload: &str) -> Result<(), crate::sql::ExecError> {
        match &self.transport {
            #[cfg(feature = "postgres")]
            Transport::Listen(pool, _) => {
                use crate::core::SqlValue;
                let binds = vec![
                    SqlValue::String(self.channel.to_string()),
                    SqlValue::String(payload.to_owned()),
                ];
                crate::sql::raw_write(pool, "SELECT pg_notify($1, $2)", binds).await?;
                Ok(())
            }
            Transport::Table(link) => link.publish(payload).await,
        }
    }

    /// Subscribe to `key`'s events from every process.
    #[must_use]
    pub fn subscribe(&self, key: K) -> Subscription<T> {
        self.subscribe_on(None, key)
    }

    /// [`Self::subscribe`], reading the table on `pool` from now on: a bus
    /// that outlives its first pool. `None` keeps the bus's own.
    pub(crate) fn subscribe_on(&self, pool: Option<&Pool>, key: K) -> Subscription<T> {
        let mut sub = self.local.subscribe(key);
        let mut resync = self.resync.clone();
        resync.mark_unchanged();
        sub.resync = Some(resync);
        match &self.transport {
            #[cfg(feature = "postgres")]
            Transport::Listen(..) => {}
            Transport::Table(link) => link.listen(pool.unwrap_or(link.pool())),
        }
        sub
    }

    /// How many in this process subscribe to `key`.
    #[must_use]
    pub fn receiver_count(&self, key: &K) -> usize {
        self.local.receiver_count(key)
    }
}

/// Tables this process must not write: the registry's, under `run-workers`.
#[cfg(all(feature = "manage", feature = "tenancy"))]
mod registry {
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Mutex, OnceLock, PoisonError};

    use super::{table, BusError};
    use crate::sql::Pool;

    /// Whether a pool's tables are the registry's.
    type IsRegistry =
        dyn Fn(Pool) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send>> + Send + Sync;

    static IS_REGISTRY: OnceLock<Box<IsRegistry>> = OnceLock::new();
    /// Its answers, by [`Pool::scope_key`].
    static CHECKED: Mutex<Option<HashMap<u64, bool>>> = Mutex::new(None);

    /// Refuse those tables for the rest of this process, and fail when a bus
    /// is on one already.
    pub(crate) async fn forbid(is_registry: Box<IsRegistry>) -> Result<(), BusError> {
        let _ = IS_REGISTRY.set(is_registry);
        for pool in table::tables() {
            refuse(&pool).await?;
        }
        Ok(())
    }

    pub(crate) async fn refuse(pool: &Pool) -> Result<(), BusError> {
        let Some(is_registry) = IS_REGISTRY.get() else {
            return Ok(());
        };
        let key = pool.scope_key();
        let checked = || CHECKED.lock().unwrap_or_else(PoisonError::into_inner);
        let known = checked().get_or_insert_default().get(&key).copied();
        let same = match known {
            Some(same) => same,
            None => {
                let same = is_registry(pool.clone()).await.map_err(BusError::Db)?;
                checked().get_or_insert_default().insert(key, same);
                same
            }
        };
        if same {
            return Err(BusError::InRegistry);
        }
        Ok(())
    }
}
#[cfg(all(feature = "manage", feature = "tenancy"))]
pub(crate) use registry::forbid as forbid_tables;
#[cfg(all(feature = "manage", feature = "tenancy"))]
use registry::refuse as refuse_registry;

#[cfg(not(all(feature = "manage", feature = "tenancy")))]
#[allow(clippy::unused_async)]
async fn refuse_registry(_: &Pool) -> Result<(), BusError> {
    Ok(())
}

#[cfg(feature = "postgres")]
mod listen {
    use std::hash::Hash;
    use std::time::Duration;

    use serde::de::DeserializeOwned;
    use sqlx::postgres::PgListener;
    use tokio::sync::watch;

    use super::{BusError, KeyedEventBus};

    pub(super) async fn listen(
        pg: &crate::sql::PgPool,
        channels: &[String],
    ) -> Result<PgListener, BusError> {
        // A listener keeps its own connection, on the pool's options and hook.
        let own = crate::sql::pg_listener_pool(pg);
        let mut listener = PgListener::connect_with(&own)
            .await
            .map_err(|e| BusError::Db(e.to_string()))?;
        listener
            .listen_all(channels.iter().map(String::as_str))
            .await
            .map_err(|e| BusError::Db(e.to_string()))?;
        Ok(listener)
    }

    /// Deliver each notification locally. A lost connection is
    /// re-opened, then every subscriber is told to resync.
    pub(super) async fn feed<K, T>(
        pg: crate::sql::PgPool,
        channels: Vec<String>,
        local: KeyedEventBus<K, T>,
        bump: watch::Sender<u64>,
        mut listener: PgListener,
    ) where
        K: DeserializeOwned + Eq + Hash + Clone + Send + Sync + 'static,
        T: DeserializeOwned + Clone + Send + 'static,
    {
        let channel = channels[0].as_str();
        loop {
            match listener.try_recv().await {
                Ok(Some(note)) => super::deliver(&local, note.channel(), note.payload()),
                Ok(None) | Err(_) => {
                    tracing::warn!(target: "rustango::sse::pg", channel, "event bus connection lost; reconnecting");
                    let mut tries = 0;
                    listener = loop {
                        match listen(&pg, &channels).await {
                            Ok(l) => break l,
                            Err(e) => {
                                tracing::warn!(target: "rustango::sse::pg", channel, error = %e, "event bus reconnect failed");
                                tries += 1;
                                let (first, max) =
                                    (Duration::from_millis(100), Duration::from_secs(10));
                                tokio::time::sleep(crate::backoff::jittered(first, max, tries))
                                    .await;
                            }
                        }
                    };
                    bump.send_modify(|n| *n += 1);
                }
            }
        }
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::http::sse::Recv;

    async fn pool() -> Pool {
        let pool = Pool::connect("sqlite::memory:").await.expect("pool");
        ensure_events_table(&pool).await.expect("table");
        pool
    }

    fn secret(b: u8) -> SessionSecret {
        SessionSecret::from_bytes(vec![b; 32])
    }

    fn channel(name: &str) -> EventChannel {
        EventChannel::new(EventScope::global("app"), name, &secret(1))
    }

    /// Ten buses on one table share one poller, whichever pool they came with.
    #[tokio::test]
    async fn one_poller_for_every_bus_of_a_table() {
        let pool = pool().await;
        let bus = |name: &str| ClusterEventBus::<i64, String>::table(&pool, channel(name)).unwrap();
        let buses: Vec<_> = (0..10).map(|n| bus(&format!("c{n}"))).collect();
        let _subs: Vec<_> = buses.iter().map(|b| b.subscribe(1)).collect();
        let pollers: std::collections::HashSet<_> = buses
            .iter()
            .map(|b| match &b.transport {
                Transport::Table(link) => link.poller_id(),
                #[cfg(feature = "postgres")]
                Transport::Listen(..) => unreachable!(),
            })
            .collect();
        assert_eq!(pollers.len(), 1);
    }

    /// The app and the channel are both checked.
    #[tokio::test]
    async fn bad_names_are_refused() {
        let pool = pool().await;
        let long = "x".repeat(64);
        for (app, name) in [("", "a"), ("a", ""), (long.as_str(), "a"), ("a\0b", "a")] {
            let c = EventChannel::new(EventScope::global(app), name, &secret(1));
            let e = ClusterEventBus::<i64, String>::table(&pool, c).err();
            assert!(matches!(e, Some(BusError::Channel(_))), "{app:?} {name:?}");
        }
    }

    /// No subscriber, no poller; the last one gone, the poller stops.
    #[tokio::test]
    async fn only_a_subscribed_bus_polls() {
        let pool = pool().await;
        let bus: ClusterEventBus<i64, String> =
            ClusterEventBus::table(&pool, channel("idle")).unwrap();
        let link = match &bus.transport {
            Transport::Table(link) => link,
            #[cfg(feature = "postgres")]
            Transport::Listen(..) => unreachable!(),
        };
        bus.publish(&1, &"unheard".to_owned()).await.unwrap();
        assert!(!link.polling(), "a bus nobody listens to polled");
        let mut sub = bus.subscribe(1);
        assert!(link.polling());
        // The poller starts at now, then reads.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        bus.publish(&1, &"heard".to_owned()).await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .expect("delivered");
        assert_eq!(got, Some(Recv::Event("heard".to_owned())));
        drop(sub);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!link.polling(), "the poller outlived its last subscriber");
    }

    /// A poller a core started goes on when the core is gone.
    #[tokio::test]
    async fn the_poller_outlives_the_core() {
        let pool = pool().await;
        let bus: ClusterEventBus<i64, String> =
            ClusterEventBus::table(&pool, channel("core")).unwrap();
        let core = crate::serve_core::TestCore::start(0, 1);
        let on = bus.clone();
        let mut sub = core.run(async move { on.subscribe(1) }).await;
        core.end().await;
        // The poller starts at now, then reads.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        bus.publish(&1, &"heard".to_owned()).await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .expect("delivered");
        assert_eq!(got, Some(Recv::Event("heard".to_owned())));
    }

    /// Two tenants' scopes give two channels.
    #[cfg(feature = "tenancy")]
    #[test]
    fn tenant_scopes_differ() {
        let a = EventScope::tenant("app", &crate::core::tenant::TenantSlug::new(1, "acme"));
        let b = EventScope::tenant("app", &crate::core::tenant::TenantSlug::new(2, "acme"));
        assert_ne!(a, b, "a reused slug is a new scope");
    }
}
