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
pub use table::{ensure_events_table, EventScope};

/// The largest payload, in bytes: PostgreSQL's `NOTIFY` limit, for both transports.
const MAX_PAYLOAD: usize = 7999;

/// Why a [`ClusterEventBus`] call failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BusError {
    #[error("ClusterEventBus::connect needs a PostgreSQL pool; use `table`")]
    NotPostgres,
    #[error("invalid channel `{0}`: 1 to 63 bytes")]
    Channel(String),
    #[error("event of {0} bytes is over the {MAX_PAYLOAD}-byte limit")]
    TooLarge(usize),
    #[error("event encoding: {0}")]
    Encode(String),
    #[error("database: {0}")]
    Db(String),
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
/// - [`Self::connect`]: PostgreSQL `LISTEN`/`NOTIFY`. Inside an `atomic`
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

fn check_channel(channel: &str) -> Result<(), BusError> {
    if channel.is_empty() || channel.len() > 63 {
        return Err(BusError::Channel(channel.to_owned()));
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
    /// `LISTEN` on `channel` and start delivering. `capacity` is each
    /// key's buffer, as for [`KeyedEventBus::new`]. Every process passes
    /// the same `secret`; buses on different secrets never meet.
    ///
    /// # Errors
    /// [`BusError::NotPostgres`], [`BusError::Channel`], or the
    /// connection failing.
    #[cfg(feature = "postgres")]
    pub async fn connect(
        pool: &Pool,
        channel: &str,
        capacity: usize,
        secret: &SessionSecret,
    ) -> Result<Self, BusError> {
        let pg = pool.as_postgres().ok_or(BusError::NotPostgres)?.clone();
        check_channel(channel)?;
        let wire = wire_channel(secret, &Pool::pg_schema_scope(&pg), channel);
        let listener = listen::listen(&pg, &wire).await?;
        let local = KeyedEventBus::new(capacity);
        let (bump, resync) = watch::channel(0);
        let feed = listen::feed::<K, T>(pg, wire.clone(), local.clone(), bump, listener);
        Ok(Self {
            local,
            channel: wire.into(),
            resync,
            transport: Transport::Listen(pool.clone(), Arc::new(AbortOnDrop(tokio::spawn(feed)))),
        })
    }

    /// A bus over the `rustango_events` table on `pool`, on any database.
    /// `scope` and `app` go into the channel and every message's MAC, so
    /// two tenants or two apps on one table never meet. Nothing is read
    /// until the first [`Self::subscribe`]; `migrate` creates the table
    /// (`manage createeventstable` without it).
    ///
    /// # Errors
    /// [`BusError::Channel`] for an empty name or one over 63 bytes.
    pub fn table(
        pool: &Pool,
        scope: &EventScope,
        app: &str,
        channel: &str,
        capacity: usize,
        secret: &SessionSecret,
    ) -> Result<Self, BusError> {
        check_channel(channel)?;
        let scope = format!("table\0{}\0{app}", scope.key());
        let wire = wire_channel(secret, &scope, channel);
        let local = KeyedEventBus::new(capacity);
        let (bump, resync) = watch::channel(0);
        let route = Arc::new(table::LocalRoute {
            local: local.clone(),
            bump,
            channel: wire.clone(),
        });
        let link = table::Link::new(pool, scope, channel, secret.clone(), route);
        Ok(Self {
            local,
            channel: wire.into(),
            resync,
            transport: Transport::Table(link),
        })
    }

    /// Also read messages sent under `previous`, while every process moves
    /// to a new secret. Table transport only.
    #[must_use]
    pub fn previous_secret(self, previous: &SessionSecret) -> Self {
        match &self.transport {
            #[cfg(feature = "postgres")]
            Transport::Listen(..) => {}
            Transport::Table(link) => link.accept_previous(previous.clone()),
        }
        self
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
        self.send(&encode(key, event)?).await.map_err(db)
    }

    /// [`Self::publish`] that keeps the driver's error, for an `atomic`
    /// block that decides by it whether to run again.
    #[cfg(feature = "mcp")]
    pub(crate) async fn publish_in_block(
        &self,
        key: &K,
        event: &T,
    ) -> Result<(), crate::sql::ExecError> {
        let payload = encode(key, event)
            .map_err(|e| crate::sql::ExecError::Driver(sqlx::Error::Protocol(e.to_string())))?;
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
        let mut sub = self.local.subscribe(key);
        let mut resync = self.resync.clone();
        resync.mark_unchanged();
        sub.resync = Some(resync);
        match &self.transport {
            #[cfg(feature = "postgres")]
            Transport::Listen(..) => {}
            Transport::Table(link) => link.listen(),
        }
        sub
    }

    /// How many in this process subscribe to `key`.
    #[must_use]
    pub fn receiver_count(&self, key: &K) -> usize {
        self.local.receiver_count(key)
    }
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
        channel: &str,
    ) -> Result<PgListener, BusError> {
        // A listener keeps its own connection, on the pool's options and hook.
        let own = crate::sql::pg_listener_pool(pg);
        let mut listener = PgListener::connect_with(&own)
            .await
            .map_err(|e| BusError::Db(e.to_string()))?;
        listener
            .listen(channel)
            .await
            .map_err(|e| BusError::Db(e.to_string()))?;
        Ok(listener)
    }

    /// Deliver each notification locally. A lost connection is
    /// re-opened, then every subscriber is told to resync.
    pub(super) async fn feed<K, T>(
        pg: crate::sql::PgPool,
        channel: String,
        local: KeyedEventBus<K, T>,
        bump: watch::Sender<u64>,
        mut listener: PgListener,
    ) where
        K: DeserializeOwned + Eq + Hash + Clone + Send + Sync + 'static,
        T: DeserializeOwned + Clone + Send + 'static,
    {
        loop {
            match listener.try_recv().await {
                Ok(Some(note)) => super::deliver(&local, &channel, note.payload()),
                Ok(None) | Err(_) => {
                    tracing::warn!(target: "rustango::sse::pg", channel, "event bus connection lost; reconnecting");
                    let mut wait = Duration::from_millis(100);
                    listener = loop {
                        match listen(&pg, &channel).await {
                            Ok(l) => break l,
                            Err(e) => {
                                tracing::warn!(target: "rustango::sse::pg", channel, error = %e, "event bus reconnect failed");
                                tokio::time::sleep(wait).await;
                                wait = (wait * 2).min(Duration::from_secs(10));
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

    /// No subscriber, no poller; the last one gone, the poller stops.
    #[tokio::test]
    async fn only_a_subscribed_bus_polls() {
        let pool = pool().await;
        let bus: ClusterEventBus<i64, String> =
            ClusterEventBus::table(&pool, &EventScope::global(), "app", "idle", 8, &secret(1))
                .unwrap();
        let Transport::Table(link) = &bus.transport else {
            unreachable!()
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

    /// Two tenants' scopes give two channels.
    #[cfg(feature = "tenancy")]
    #[test]
    fn tenant_scopes_differ() {
        let a = EventScope::tenant(&crate::core::tenant::TenantSlug::new(1, "acme"));
        let b = EventScope::tenant(&crate::core::tenant::TenantSlug::new(2, "acme"));
        assert_ne!(a, b, "a reused slug is a new scope");
    }
}
