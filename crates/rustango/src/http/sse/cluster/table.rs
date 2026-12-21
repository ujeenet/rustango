//! The table transport: `rustango_events` rows, read by one poller per
//! table and process, and only while this process has a subscriber.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use tokio::sync::watch;

use super::{BusError, KeyedEventBus};
use crate::auth::signed_cookie::SessionSecret;
use crate::core::SqlValue;
use crate::sql::{DialectKind, Pool};

/// The table every table-transport bus writes to.
const TABLE: &str = "rustango_events";
/// How often a poller reads.
const POLL_EVERY: Duration = Duration::from_secs(1);
/// How long a row stays, on the database's clock.
const RETENTION: Duration = Duration::from_secs(600);
/// Rows read per poll; over it the poller skips ahead and sends a resync.
const ROWS_PER_POLL: usize = 1000;
/// Missing ids remembered; past it the poller sends a resync.
const MAX_GAPS: usize = 1000;
/// Rows deleted per purge, and polls between two purges.
const PURGE_BATCH: usize = 500;
const PURGE_EVERY: u32 = 30;
/// The MAC's tag: its version.
const MAC_TAG: &[u8] = b"rustango.event-table.v1";

/// Whose events a table bus carries: one tenant's or the whole app's.
/// It goes into the channel and the MAC, so two scopes never meet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventScope(String);

impl EventScope {
    /// Events of the whole app.
    #[must_use]
    pub fn global() -> Self {
        Self("global".to_owned())
    }

    /// Events of one tenant: its namespace holds the org id, so a reused
    /// slug is a new scope.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant(tenant: &crate::core::tenant::TenantSlug) -> Self {
        Self(format!("tenant:{}", tenant.namespace()))
    }

    pub(super) fn key(&self) -> &str {
        &self.0
    }
}

/// Where a poller hands one channel's verified payloads.
pub(super) trait Route: Send + Sync {
    fn deliver(&self, payload: &str);
    fn resync(&self);
    /// Someone in this process subscribes.
    fn listening(&self) -> bool;
}

/// A bus's local side.
pub(super) struct LocalRoute<K, T> {
    pub(super) local: KeyedEventBus<K, T>,
    pub(super) bump: watch::Sender<u64>,
    pub(super) channel: String,
}

impl<K, T> Route for LocalRoute<K, T>
where
    K: DeserializeOwned + Eq + Hash + Clone + Send + Sync + 'static,
    T: DeserializeOwned + Clone + Send + 'static,
{
    fn deliver(&self, payload: &str) {
        super::deliver(&self.local, &self.channel, payload);
    }

    fn resync(&self) {
        self.bump.send_modify(|n| *n += 1);
    }

    fn listening(&self) -> bool {
        self.local.topic_count() > 0
    }
}

/// One bus on one table: its scope, name, keys and route. Each key has
/// its own wire channel: the first sends, an older one is still read.
pub(super) struct Link {
    pool: Pool,
    poller: Arc<Poller>,
    scope: String,
    name: String,
    keys: Mutex<Vec<(Arc<str>, SessionSecret)>>,
    route: Arc<dyn Route>,
}

impl Link {
    pub(super) fn new(
        pool: &Pool,
        scope: String,
        name: &str,
        secret: SessionSecret,
        route: Arc<dyn Route>,
    ) -> Arc<Self> {
        let poller = Poller::of(pool);
        let wire: Arc<str> = super::wire_channel(&secret, &scope, name).into();
        let link = Arc::new(Self {
            pool: pool.clone(),
            poller: Arc::clone(&poller),
            scope,
            name: name.to_owned(),
            keys: Mutex::new(vec![(Arc::clone(&wire), secret)]),
            route,
        });
        poller.add(&link, wire);
        link
    }

    /// Read messages sent under `previous` too, on its own channel.
    pub(super) fn accept_previous(self: &Arc<Self>, previous: SessionSecret) {
        let wire: Arc<str> = super::wire_channel(&previous, &self.scope, &self.name).into();
        lock(&self.keys).push((Arc::clone(&wire), previous));
        self.poller.add(self, wire);
    }

    /// Whether this table's poller runs now.
    #[cfg(test)]
    pub(super) fn polling(&self) -> bool {
        lock(&self.poller.task).as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Start this table's poller if it sleeps.
    pub(super) fn listen(&self) {
        self.poller.wake(&self.pool);
    }

    /// The MAC over version, scope, channel, id, time and payload.
    fn mac(&self, key: &SessionSecret, wire: &str, id: i64, at: DateTime<Utc>, payload: &str) -> String {
        let msg = format!(
            "{}\0{wire}\0{id}\0{}\0{payload}",
            self.scope,
            at.timestamp_micros()
        );
        let tag = crate::auth::signed_cookie::sign_tagged(key, MAC_TAG, msg.as_bytes());
        crate::hex::hex_encode(&tag)
    }

    fn verify(&self, row: &Row) -> bool {
        lock(&self.keys)
            .iter()
            .filter(|(wire, _)| **wire == *row.channel)
            .any(|(wire, key)| {
                let want = self.mac(key, wire, row.id, row.at, &row.payload);
                crate::crypto::internal::constant_time_compare(want.as_bytes(), row.mac.as_bytes())
            })
    }

    /// Insert the row, then sign it: the MAC covers the id the database
    /// gave. Both join an open `atomic` block; outside one, a poll between
    /// the two sees no MAC yet and asks again.
    pub(super) async fn publish(&self, payload: &str) -> Result<(), crate::sql::ExecError> {
        let pool = &self.pool;
        let d = pool.dialect();
        let at = whole_micros(Utc::now());
        let insert = format!(
            "INSERT INTO {TABLE} (channel, payload, mac, created_at) VALUES ({}, {}, '', {})",
            d.placeholder(1),
            d.placeholder(2),
            d.placeholder(3),
        );
        let (wire, key) = lock(&self.keys)[0].clone();
        let binds = vec![
            SqlValue::String(wire.to_string()),
            SqlValue::String(payload.to_owned()),
            SqlValue::DateTime(at),
        ];
        let id = crate::sql::raw_insert_id(&insert, binds, "id", pool).await?;
        let mac = self.mac(&key, &wire, id, at, payload);
        let sign = format!(
            "UPDATE {TABLE} SET mac = {} WHERE id = {}",
            d.placeholder(1),
            d.placeholder(2)
        );
        crate::sql::raw_write(pool, &sign, vec![SqlValue::String(mac), SqlValue::I64(id)]).await?;
        Ok(())
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `at` cut to whole microseconds, as every backend stores it.
fn whole_micros(at: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(at.timestamp_micros()).unwrap_or(at)
}

/// One stored event.
struct Row {
    id: i64,
    channel: String,
    payload: String,
    mac: String,
    at: DateTime<Utc>,
}

type RawRow = (i64, String, String, String, DateTime<Utc>);

impl From<RawRow> for Row {
    fn from((id, channel, payload, mac, at): RawRow) -> Self {
        Self {
            id,
            channel,
            payload,
            mac,
            at,
        }
    }
}

/// One table's reader in this process, shared by every bus on it.
pub(super) struct Poller {
    /// The newest subscriber's pool: its owner may close an older one.
    pool: Mutex<Pool>,
    links: Mutex<HashMap<Arc<str>, Vec<Weak<Link>>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// Pollers by table: the pool's server, database and schema.
fn pollers() -> &'static Mutex<HashMap<u64, Weak<Poller>>> {
    static POLLERS: OnceLock<Mutex<HashMap<u64, Weak<Poller>>>> = OnceLock::new();
    POLLERS.get_or_init(Mutex::default)
}

impl Poller {
    fn of(pool: &Pool) -> Arc<Self> {
        let mut all = lock(pollers());
        all.retain(|_, p| p.strong_count() > 0);
        let key = pool.scope_key();
        if let Some(poller) = all.get(&key).and_then(Weak::upgrade) {
            return poller;
        }
        let poller = Arc::new(Self {
            pool: Mutex::new(pool.clone()),
            links: Mutex::default(),
            task: Mutex::default(),
        });
        all.insert(key, Arc::downgrade(&poller));
        poller
    }

    fn add(&self, link: &Arc<Link>, wire: Arc<str>) {
        let mut links = lock(&self.links);
        links.retain(|_, l| {
            l.retain(|l| l.strong_count() > 0);
            !l.is_empty()
        });
        links.entry(wire).or_default().push(Arc::downgrade(link));
    }

    /// The live links that have a subscriber.
    fn listening(&self) -> bool {
        lock(&self.links)
            .values()
            .flatten()
            .filter_map(Weak::upgrade)
            .any(|l| l.route.listening())
    }

    fn wake(self: &Arc<Self>, pool: &Pool) {
        *lock(&self.pool) = pool.clone();
        let mut task = lock(&self.task);
        if task.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        // Weak: a running poller must not keep its buses' table alive.
        let me = Arc::downgrade(self);
        *task = Some(tokio::spawn(run(me)));
    }

    /// Stop when no bus here has a subscriber. Decided under the task lock
    /// and the task forgotten there, so a later subscribe starts a new one.
    fn stop_if_idle(&self) -> bool {
        let mut task = lock(&self.task);
        let idle = !self.listening();
        if idle {
            *task = None;
        }
        idle
    }

    fn deliver(&self, row: &Row) {
        let links: Vec<Arc<Link>> = lock(&self.links)
            .get(row.channel.as_str())
            .map(|l| l.iter().filter_map(Weak::upgrade).collect())
            .unwrap_or_default();
        for link in links {
            if link.verify(row) {
                link.route.deliver(&row.payload);
            } else {
                tracing::warn!(target: "rustango::sse::table", id = row.id, "event with a bad MAC; dropped");
            }
        }
    }

    fn resync_all(&self) {
        let links: Vec<Arc<Link>> = lock(&self.links)
            .values()
            .flatten()
            .filter_map(Weak::upgrade)
            .collect();
        for link in links {
            link.route.resync();
        }
    }
}

/// A poller's place in the table.
struct Cursor {
    last: i64,
    /// Ids above a delivered one not seen yet, with when they were missed.
    gaps: BTreeMap<i64, Instant>,
    ok_at: Instant,
    polls: u32,
}

impl Cursor {
    /// Note `id`, the next row read: the ids skipped before it are gaps.
    /// `false` when there are too many to keep.
    fn advance(&mut self, id: i64) -> bool {
        let now = Instant::now();
        let skipped = id.saturating_sub(self.last).saturating_sub(1);
        if usize::try_from(skipped).map_or(true, |n| n + self.gaps.len() > MAX_GAPS) {
            self.last = id;
            return false;
        }
        for missing in self.last + 1..id {
            self.gaps.insert(missing, now);
        }
        self.last = self.last.max(id);
        true
    }
}

async fn run(poller: Weak<Poller>) {
    let mut cursor: Option<Cursor> = None;
    // Failing since the last good poll, and whether rows may be lost by it.
    let (mut failing, mut missed) = (false, false);
    loop {
        let Some(p) = poller.upgrade() else {
            return;
        };
        if p.stop_if_idle() {
            return;
        }
        match step(&p, &mut cursor).await {
            Ok(()) => {
                if let Some(c) = cursor.as_mut() {
                    c.ok_at = Instant::now();
                }
                failing = false;
                if std::mem::take(&mut missed) {
                    p.resync_all();
                }
            }
            Err(e) => {
                if !std::mem::replace(&mut failing, true) {
                    tracing::warn!(target: "rustango::sse::table", error = %e, "event poll failed; retrying");
                }
                // Away too long: the rows may be purged, so start again at now.
                if cursor.as_ref().is_some_and(|c| c.ok_at.elapsed() > RETENTION / 2) {
                    cursor = None;
                }
                missed |= cursor.is_none();
            }
        }
        drop(p);
        tokio::time::sleep(POLL_EVERY).await;
    }
}

/// One poll: new rows, then the missing ones, then now and then a purge.
async fn step(p: &Poller, cursor: &mut Option<Cursor>) -> Result<(), crate::sql::ExecError> {
    let pool = &lock(&p.pool).clone();
    let d = pool.dialect();
    let Some(c) = cursor.as_mut() else {
        // A new poller starts at now.
        *cursor = Some(Cursor {
            last: max_id(pool).await?,
            gaps: BTreeMap::new(),
            ok_at: Instant::now(),
            polls: 0,
        });
        return Ok(());
    };
    let sql = format!(
        "SELECT id, channel, payload, mac, created_at FROM {TABLE} WHERE id > {} \
         ORDER BY id LIMIT {}",
        d.placeholder(1),
        ROWS_PER_POLL + 1
    );
    let rows: Vec<RawRow> = crate::sql::raw_query_pool(&sql, vec![SqlValue::I64(c.last)], pool).await?;
    if rows.len() > ROWS_PER_POLL {
        // One loud channel must not hold the rest back.
        c.last = max_id(pool).await?;
        c.gaps.clear();
        p.resync_all();
        return Ok(());
    }
    let mut lost = false;
    for row in rows.into_iter().map(Row::from) {
        lost |= !c.advance(row.id);
        if row.mac.is_empty() {
            // Inserted, not signed yet: ask again.
            c.gaps.insert(row.id, Instant::now());
        } else {
            p.deliver(&row);
        }
    }
    if lost {
        c.gaps.clear();
        p.resync_all();
    }
    c.gaps.retain(|_, at| at.elapsed() < RETENTION);
    if !c.gaps.is_empty() {
        let ids: Vec<i64> = c.gaps.keys().copied().take(PURGE_BATCH).collect();
        let marks: Vec<String> = (1..=ids.len()).map(|n| d.placeholder(n)).collect();
        let sql = format!(
            "SELECT id, channel, payload, mac, created_at FROM {TABLE} WHERE id IN ({})",
            marks.join(", ")
        );
        let binds = ids.into_iter().map(SqlValue::I64).collect();
        let found: Vec<RawRow> = crate::sql::raw_query_pool(&sql, binds, pool).await?;
        for row in found.into_iter().map(Row::from) {
            if !row.mac.is_empty() {
                c.gaps.remove(&row.id);
                p.deliver(&row);
            }
        }
    }
    c.polls = c.polls.wrapping_add(1);
    if c.polls % PURGE_EVERY == 0 {
        purge(pool).await?;
    }
    Ok(())
}

async fn max_id(pool: &Pool) -> Result<i64, crate::sql::ExecError> {
    let sql = format!("SELECT COALESCE(MAX(id), 0) FROM {TABLE}");
    let rows: Vec<(i64,)> = crate::sql::raw_query_pool(&sql, Vec::new(), pool).await?;
    Ok(rows.first().map_or(0, |r| r.0))
}

/// One batch of rows past the retention, on the database's clock.
async fn purge(pool: &Pool) -> Result<u64, crate::sql::ExecError> {
    let d = pool.dialect();
    let now = format!("SELECT {} AS now", d.utc_now_sql());
    let now: Vec<(DateTime<Utc>,)> = crate::sql::raw_query_pool(&now, Vec::new(), pool).await?;
    let Some((now,)) = now.into_iter().next() else {
        return Ok(0);
    };
    let cutoff = now - chrono::Duration::from_std(RETENTION).unwrap_or_default();
    let cond = format!("created_at < {}", d.placeholder(1));
    let sql = crate::sql::delete_batch_sql(d, TABLE, "id", &cond, PURGE_BATCH);
    crate::sql::raw_execute_pool(&sql, vec![SqlValue::DateTime(cutoff)], pool).await
}

/// `rustango_events` on `d`'s backend.
fn table_sql(d: &dyn crate::sql::Dialect) -> String {
    match d.kind() {
        DialectKind::Mysql => format!(
            "CREATE TABLE IF NOT EXISTS {TABLE} (\
             id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, \
             channel VARCHAR(64) NOT NULL, \
             payload TEXT NOT NULL, \
             mac VARCHAR(64) NOT NULL, \
             created_at DATETIME(6) NOT NULL)"
        ),
        DialectKind::Sqlite => format!(
            "CREATE TABLE IF NOT EXISTS {TABLE} (\
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             channel TEXT NOT NULL, \
             payload TEXT NOT NULL, \
             mac TEXT NOT NULL, \
             created_at TEXT NOT NULL)"
        ),
        _ => format!(
            "CREATE TABLE IF NOT EXISTS {TABLE} (\
             id BIGSERIAL PRIMARY KEY, \
             channel VARCHAR(64) NOT NULL, \
             payload TEXT NOT NULL, \
             mac VARCHAR(64) NOT NULL, \
             created_at TIMESTAMPTZ NOT NULL)"
        ),
    }
}

/// The purge reads by age.
const INDEXES: &[crate::sql::BootIndex] = &[crate::sql::BootIndex {
    name: "rustango_events_created_idx",
    columns: &["created_at"],
    unique: false,
    partial: None,
}];

/// Create `rustango_events` and its index on `pool`, for an app that runs
/// no `migrate`; safe at every boot.
///
/// # Errors
/// [`BusError::Db`] with the driver's error.
pub async fn ensure_events_table(pool: &Pool) -> Result<(), BusError> {
    ensure_table(pool).await.map_err(super::db)
}

async fn ensure_table(pool: &Pool) -> Result<(), crate::sql::ExecError> {
    crate::sql::run_ddl_idempotent(&table_sql(pool.dialect()), pool).await?;
    crate::sql::ensure_indexes(pool, TABLE, INDEXES).await
}

// A tenant's events live in its own database; a tenant role creates no table.
inventory::submit! {
    crate::migrate::ensure::BootstrapTable {
        table: TABLE,
        holder: crate::migrate::ensure::BootstrapHolder::Tenant,
        ensure: |pool| Box::pin(ensure_table(pool)),
        ddl: |d| {
            let indexes = INDEXES.iter().map(|ix| ix.ddl(d, TABLE));
            Ok(std::iter::once(table_sql(d)).chain(indexes).collect())
        },
    }
}
