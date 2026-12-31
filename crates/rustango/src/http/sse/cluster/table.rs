//! The table transport: `rustango_events` rows, read by one poller per
//! table and process, and only while this process has a subscriber.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use tokio::sync::watch;

use super::{BusError, KeyedEventBus};
use crate::auth::signed_cookie::SessionSecret;
use crate::core::SqlValue;
use crate::sql::{DialectKind, ExecError, Pool};

/// The table every table-transport bus writes to.
const TABLE: &str = crate::core::framework_table("rustango_events");
/// How often a poller reads.
const POLL_EVERY: Duration = Duration::from_secs(1);
/// How long a row stays, on the database's clock.
const RETENTION: Duration = Duration::from_secs(600);
/// Rows read per poll; over it the poller skips ahead and sends a resync.
const ROWS_PER_POLL: usize = 1000;
/// Missing ids remembered; past it the poller sends a resync.
const MAX_GAPS: usize = 1000;
/// Ids asked for in one statement.
const IDS_PER_QUERY: usize = 500;
/// How many ids below a new starting point may still be in an open block.
const LOOKBACK: i64 = 200;
/// How long an id is asked for that this server's numbering may never use
/// (`auto_increment_increment` over 1).
const UNUSED_ID_WAIT: Duration = Duration::from_secs(60);
/// After a skip ahead, a second resync covers blocks that commit late.
const LATE_RESYNC: Duration = Duration::from_secs(5);
/// Rows per purge statement, statements per purge, polls between two purges.
const PURGE_BATCH: usize = 500;
const PURGE_BATCHES: usize = 4;
const PURGE_EVERY: u32 = 30;
/// Least time between two purges a publisher starts, per table and process.
const PUBLISHER_PURGE_EVERY: Duration = Duration::from_secs(60);
/// The MAC's tag: its version.
const MAC_TAG: &[u8] = b"rustango.event-table.v1";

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
    #[cfg(all(test, feature = "sqlite"))]
    pub(super) fn polling(&self) -> bool {
        lock(&self.poller.task)
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    #[cfg(all(test, feature = "sqlite"))]
    pub(super) fn poller_id(&self) -> usize {
        Arc::as_ptr(&self.poller) as usize
    }

    /// Start this table's poller if it sleeps; it reads on `pool` from now on.
    pub(super) fn listen(&self, pool: &Pool) {
        self.poller.wake(pool);
    }

    pub(super) fn pool(&self) -> &Pool {
        &self.pool
    }

    /// The MAC over version, scope, channel, id, time and payload.
    fn mac(
        &self,
        key: &SessionSecret,
        wire: &str,
        id: i64,
        at: DateTime<Utc>,
        payload: &str,
    ) -> String {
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

    /// Insert the row, read the time the database gave it, then sign: the MAC
    /// covers the id and that time. All join an open `atomic` block; outside
    /// one, a poll in between sees no MAC yet and asks again.
    pub(super) async fn publish(&self, payload: &str) -> Result<(), ExecError> {
        let pool = &self.pool;
        let d = pool.dialect();
        let insert = format!(
            "INSERT INTO {TABLE} (channel, payload, mac, created_at) VALUES ({}, {}, '', {})",
            d.placeholder(1),
            d.placeholder(2),
            d.utc_now_sql(),
        );
        let (wire, key) = lock(&self.keys)[0].clone();
        let binds = vec![
            SqlValue::String(wire.to_string()),
            SqlValue::String(payload.to_owned()),
        ];
        let id = crate::sql::raw_insert_id(&insert, binds, "id", pool).await?;
        let written = format!(
            "SELECT created_at FROM {TABLE} WHERE id = {}",
            d.placeholder(1)
        );
        let at: Vec<(DateTime<Utc>,)> =
            crate::sql::raw_query_pool(&written, vec![SqlValue::I64(id)], pool).await?;
        let Some((at,)) = at.into_iter().next() else {
            return Err(sqlx::Error::RowNotFound.into());
        };
        let mac = self.mac(&key, &wire, id, at, payload);
        let sign = format!(
            "UPDATE {TABLE} SET mac = {} WHERE id = {}",
            d.placeholder(1),
            d.placeholder(2)
        );
        crate::sql::raw_write(pool, &sign, vec![SqlValue::String(mac), SqlValue::I64(id)]).await?;
        purge_after_publish(pool);
        Ok(())
    }
}

/// When a publisher here last purged each table.
fn purged() -> &'static Mutex<HashMap<u64, Instant>> {
    static PURGED: OnceLock<Mutex<HashMap<u64, Instant>>> = OnceLock::new();
    PURGED.get_or_init(Mutex::default)
}

/// Now and then purge in the background, so a table nobody listens to stays
/// small. After the commit and off the caller's path: it cannot fail or slow
/// the publish.
fn purge_after_publish(pool: &Pool) {
    {
        let mut purged = lock(purged());
        purged.retain(|_, at| at.elapsed() < PUBLISHER_PURGE_EVERY);
        if purged.contains_key(&pool.scope_key()) {
            return;
        }
        purged.insert(pool.scope_key(), Instant::now());
    }
    let own = pool.clone();
    crate::sql::after_commit_on(pool, move || {
        crate::serve_core::spawn_on_main(async move {
            loop {
                match purge(&own).await {
                    Ok(true) => tokio::task::yield_now().await,
                    Ok(false) => return,
                    Err(error) => {
                        tracing::debug!(target: "rustango::sse::table", %error, "event purge failed; tried again later");
                        return;
                    }
                }
            }
        });
    });
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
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
        *task = Some(crate::serve_core::spawn_on_main(run(me)));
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
    /// The highest id read; 0 when the table was empty at the start.
    last: i64,
    /// Ids below `last` not seen yet, with when they were missed.
    gaps: BTreeMap<i64, Instant>,
    numbering: Numbering,
    /// The last good poll, on both clocks: a paused machine stops the first.
    seen: (Instant, SystemTime),
    polls: u32,
    purge_due: bool,
    late_resync: Option<Instant>,
}

/// Which ids the server hands out: every one, or with
/// `auto_increment_increment` over 1 only those of the writers' offsets.
struct Numbering {
    step: i64,
    offsets: HashSet<i64>,
}

impl Numbering {
    fn note(&mut self, id: i64) {
        if self.step > 1 {
            self.offsets.insert(id % self.step);
        }
    }

    /// `false`: no row with this offset was ever read, so likely none exists.
    fn used(&self, id: i64) -> bool {
        self.step <= 1 || self.offsets.contains(&(id % self.step))
    }
}

impl Cursor {
    fn new(last: i64, step: i64) -> Self {
        Self {
            last,
            gaps: BTreeMap::new(),
            numbering: Numbering {
                step,
                offsets: HashSet::new(),
            },
            seen: (Instant::now(), SystemTime::now()),
            polls: 0,
            purge_due: true,
            late_resync: None,
        }
    }

    /// Note `id`, the next row read: the ids skipped before it are gaps.
    /// `false` when some had to be given up.
    fn advance(&mut self, id: i64) -> bool {
        // The table was empty: ids long before the first row are purged.
        let from = if self.last == 0 {
            (id - 1 - LOOKBACK).max(0)
        } else {
            self.last
        };
        self.numbering.note(id);
        self.last = self.last.max(id);
        self.miss(from + 1..id)
    }

    /// Ask for `ids` again. `false` when some had to be given up: the oldest.
    fn miss(&mut self, ids: std::ops::Range<i64>) -> bool {
        let now = Instant::now();
        let room = i64::try_from(MAX_GAPS).unwrap_or(i64::MAX);
        let from = ids.start.max(ids.end.saturating_sub(room));
        for id in from..ids.end {
            self.gaps.entry(id).or_insert(now);
        }
        if self.gaps.len() > MAX_GAPS {
            let numbering = &self.numbering;
            self.gaps.retain(|id, _| numbering.used(*id));
        }
        let over = self.gaps.len().saturating_sub(MAX_GAPS);
        for _ in 0..over {
            self.gaps.pop_first();
        }
        from == ids.start && over == 0
    }

    /// Give up on ids a rolled back block took, or that no server hands out.
    fn expire(&mut self) {
        let numbering = &self.numbering;
        self.gaps.retain(|id, at| {
            let wait = if numbering.used(*id) {
                RETENTION
            } else {
                UNUSED_ID_WAIT
            };
            at.elapsed() < wait
        });
    }

    /// The last good poll is so long ago that rows may be purged unread.
    fn away(&self) -> bool {
        let wall = self.seen.1.elapsed().unwrap_or_default();
        self.seen.0.elapsed().max(wall) > RETENTION / 2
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
        if cursor.as_ref().is_some_and(Cursor::away) {
            (cursor, missed) = (None, true);
        }
        match poll(&p, &mut cursor).await {
            Ok(()) => {
                failing = false;
                match cursor.as_mut() {
                    Some(c) => c.seen = (Instant::now(), SystemTime::now()),
                    // The table was made anew: start again.
                    None => missed = true,
                }
                if cursor.is_some() && std::mem::take(&mut missed) {
                    p.resync_all();
                }
            }
            Err(e) => {
                if !std::mem::replace(&mut failing, true) {
                    tracing::warn!(target: "rustango::sse::table", error = %e, "event poll failed; retrying");
                }
                missed |= cursor.is_none();
            }
        }
        drop(p);
        tokio::time::sleep(POLL_EVERY).await;
    }
}

/// [`step`] with a time limit: a database gone silent must not stop events
/// for good. Cut off half way it leaves no cursor, as what it skipped is unknown.
async fn poll(p: &Poller, cursor: &mut Option<Cursor>) -> Result<(), ExecError> {
    let pool = lock(&p.pool).clone();
    let polled = crate::sql::within(&pool, step(p, cursor)).await;
    if polled.is_err() {
        *cursor = None;
    }
    polled?
}

/// One poll: new rows, then the missing ones, then now and then a purge.
/// It leaves no cursor when the table was made anew.
async fn step(p: &Poller, cursor: &mut Option<Cursor>) -> Result<(), ExecError> {
    let pool = &lock(&p.pool).clone();
    let Some(c) = cursor.as_mut() else {
        super::refuse_registry(pool)
            .await
            .map_err(|e| ExecError::Driver(sqlx::Error::Protocol(e.to_string())))?;
        *cursor = Some(start(pool).await?);
        return Ok(());
    };
    let d = pool.dialect();
    let sql = format!(
        "SELECT id, channel, payload, mac, created_at FROM {TABLE} WHERE id > {} \
         ORDER BY id LIMIT {}",
        d.placeholder(1),
        ROWS_PER_POLL + 1
    );
    let rows: Vec<RawRow> =
        crate::sql::raw_query_pool(&sql, vec![SqlValue::I64(c.last)], pool).await?;
    let mut lost = false;
    if rows.len() > ROWS_PER_POLL {
        // One loud channel must not hold the rest back.
        let from = c.last;
        c.last = max_id(pool).await?;
        look_back(pool, c, from).await?;
        c.late_resync = Some(Instant::now() + LATE_RESYNC);
        lost = true;
    } else {
        for row in rows.into_iter().map(Row::from) {
            lost |= !c.advance(row.id);
            if row.mac.is_empty() {
                // Inserted, not signed yet: ask again.
                lost |= !c.miss(row.id..row.id + 1);
            } else {
                p.deliver(&row);
            }
        }
    }
    if c.late_resync.is_some_and(|at| Instant::now() >= at) {
        c.late_resync = None;
        lost = true;
    }
    if lost {
        p.resync_all();
    }
    c.expire();
    let missing: Vec<i64> = c.gaps.keys().copied().collect();
    for ids in missing.chunks(IDS_PER_QUERY) {
        for row in rows_of(pool, ids).await? {
            if !row.mac.is_empty() {
                c.gaps.remove(&row.id);
                c.numbering.note(row.id);
                p.deliver(&row);
            }
        }
    }
    if c.polls % PURGE_EVERY == 0 {
        c.purge_due = true;
        let max = max_id(pool).await?;
        if max > 0 && max < c.last {
            *cursor = None;
            return Ok(());
        }
    }
    c.polls = c.polls.wrapping_add(1);
    if c.purge_due {
        // The rows are delivered: a purge that fails must not count as a failed poll.
        c.purge_due = purge(pool).await.unwrap_or_else(|error| {
            tracing::debug!(target: "rustango::sse::table", %error, "event purge failed; tried again later");
            false
        });
    }
    Ok(())
}

/// A new poller starts at now: after the highest id, with the ids just below
/// it that an open block may still commit.
async fn start(pool: &Pool) -> Result<Cursor, ExecError> {
    let step = match pool.dialect().kind() {
        DialectKind::Mysql => {
            let sql = "SELECT CAST(@@auto_increment_increment AS SIGNED)";
            let rows: Vec<(i64,)> = crate::sql::raw_query_pool(sql, Vec::new(), pool).await?;
            rows.first().map_or(1, |r| r.0)
        }
        _ => 1,
    };
    let mut c = Cursor::new(max_id(pool).await?, step);
    look_back(pool, &mut c, 0).await?;
    Ok(c)
}

/// Note the missing ids among the [`LOOKBACK`] up to `c.last`, above `from`
/// and above the lowest row there: older ones are purged.
async fn look_back(pool: &Pool, c: &mut Cursor, from: i64) -> Result<(), ExecError> {
    let from = from.max(c.last - LOOKBACK);
    let d = pool.dialect();
    let sql = format!(
        "SELECT id FROM {TABLE} WHERE id > {} AND id <= {} ORDER BY id",
        d.placeholder(1),
        d.placeholder(2)
    );
    let binds = vec![SqlValue::I64(from), SqlValue::I64(c.last)];
    let ids: Vec<(i64,)> = crate::sql::raw_query_pool(&sql, binds, pool).await?;
    let mut next = match ids.first() {
        Some((first,)) => *first,
        None => return Ok(()),
    };
    for (id,) in ids {
        c.numbering.note(id);
        c.miss(next..id);
        next = id + 1;
    }
    Ok(())
}

async fn rows_of(pool: &Pool, ids: &[i64]) -> Result<Vec<Row>, ExecError> {
    let d = pool.dialect();
    let marks: Vec<String> = (1..=ids.len()).map(|n| d.placeholder(n)).collect();
    let sql = format!(
        "SELECT id, channel, payload, mac, created_at FROM {TABLE} WHERE id IN ({}) ORDER BY id",
        marks.join(", ")
    );
    let binds = ids.iter().copied().map(SqlValue::I64).collect();
    let rows: Vec<RawRow> = crate::sql::raw_query_pool(&sql, binds, pool).await?;
    Ok(rows.into_iter().map(Row::from).collect())
}

async fn max_id(pool: &Pool) -> Result<i64, ExecError> {
    let sql = format!("SELECT COALESCE(MAX(id), 0) FROM {TABLE}");
    let rows: Vec<(i64,)> = crate::sql::raw_query_pool(&sql, Vec::new(), pool).await?;
    Ok(rows.first().map_or(0, |r| r.0))
}

/// Delete rows past the retention, on the database's clock, in a few small
/// batches. `true` when more may wait.
async fn purge(pool: &Pool) -> Result<bool, ExecError> {
    let d = pool.dialect();
    let cutoff = d.utc_now_plus_secs_sql(&format!("-{}", RETENTION.as_secs()));
    let cond = format!("created_at < {cutoff}");
    let sql = crate::sql::delete_batch_sql(d, TABLE, "id", &cond, "created_at", PURGE_BATCH);
    for _ in 0..PURGE_BATCHES {
        let n = crate::sql::raw_execute_pool(&sql, Vec::new(), pool).await?;
        if n < PURGE_BATCH as u64 {
            return Ok(false);
        }
    }
    Ok(true)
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

async fn ensure_table(pool: &Pool) -> Result<(), ExecError> {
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

/// Every table a bus of this process is on.
#[cfg(all(feature = "manage", feature = "tenancy"))]
pub(super) fn tables() -> Vec<Pool> {
    lock(pollers())
        .values()
        .filter_map(Weak::upgrade)
        .map(|p| lock(&p.pool).clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gaps(c: &Cursor) -> Vec<i64> {
        c.gaps.keys().copied().collect()
    }

    /// The ids before the first row of a purged table are not all gaps.
    #[test]
    fn an_empty_table_looks_back_a_little_only() {
        let mut c = Cursor::new(0, 1);
        assert!(c.advance(3));
        assert_eq!(gaps(&c), [1, 2]);
        let mut c = Cursor::new(0, 1);
        assert!(c.advance(50_000), "a purged past is no loss");
        assert_eq!(c.gaps.len() as i64, LOOKBACK);
    }

    /// Past the cap the oldest go, and the caller is told.
    #[test]
    fn too_many_gaps_drop_the_oldest() {
        let mut c = Cursor::new(1, 1);
        assert!(c.advance(MAX_GAPS as i64 + 2));
        assert!(!c.advance(MAX_GAPS as i64 + 4), "one too many");
        assert_eq!(c.gaps.len(), MAX_GAPS);
        assert!(!c.gaps.contains_key(&2) && c.gaps.contains_key(&(MAX_GAPS as i64 + 3)));
    }

    /// A server that numbers in steps of 7 leaves ids nobody uses: they never
    /// push out a real gap or cause a resync.
    #[test]
    fn unused_numbers_are_no_loss() {
        let mut c = Cursor::new(7, 7);
        c.numbering.note(7);
        assert!(c.advance(21), "14 is a real gap");
        for n in 4..2000 {
            assert!(c.advance(n * 7), "resync at {n}");
        }
        assert!(c.gaps.contains_key(&14));
        let old = Instant::now().checked_sub(UNUSED_ID_WAIT * 2).unwrap();
        c.gaps.values_mut().for_each(|at| *at = old);
        c.expire();
        assert_eq!(gaps(&c), [14]);
    }

    /// A poller paused for long starts again, whichever clock saw it.
    #[test]
    fn a_long_pause_is_away() {
        let mut c = Cursor::new(1, 1);
        assert!(!c.away());
        c.seen.1 = SystemTime::now() - RETENTION;
        assert!(c.away());
    }

    #[cfg(feature = "sqlite")]
    async fn table_with(ids: impl Iterator<Item = i64>) -> Pool {
        let pool = Pool::connect("sqlite::memory:").await.expect("pool");
        ensure_events_table(&pool).await.expect("table");
        add(&pool, ids).await;
        pool
    }

    #[cfg(feature = "sqlite")]
    async fn add(pool: &Pool, ids: impl Iterator<Item = i64>) {
        let now = pool.dialect().utc_now_sql();
        let rows: Vec<String> = ids
            .map(|id| format!("({id}, 'c', '', 'x', {now})"))
            .collect();
        let sql = format!(
            "INSERT INTO {TABLE} (id, channel, payload, mac, created_at) VALUES {}",
            rows.join(", ")
        );
        crate::sql::raw_execute_pool(&sql, Vec::new(), pool)
            .await
            .expect("insert");
    }

    /// A skip ahead keeps the gaps it had, notes the new ones near the top
    /// and plans the second resync.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_skip_ahead_keeps_recent_gaps() {
        let pool = table_with([1, 3].into_iter()).await;
        let p = Poller::of(&pool);
        let mut c = None;
        step(&p, &mut c).await.unwrap();
        assert_eq!(gaps(c.as_ref().unwrap()), [2]);
        add(&pool, (4..1500).filter(|id| *id != 1450)).await;
        step(&p, &mut c).await.unwrap();
        let c = c.unwrap();
        assert_eq!((c.last, gaps(&c)), (1499, vec![2, 1450]));
        assert!(c.late_resync.is_some());
    }

    /// Every gap is asked for, not only the lowest ones.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn every_gap_is_asked_for() {
        let pool = table_with([1, 1000].into_iter()).await;
        let p = Poller::of(&pool);
        let mut c = Cursor::new(1, 1);
        assert!(c.advance(1000));
        let mut c = Some(c);
        add(&pool, 2..1000).await;
        step(&p, &mut c).await.unwrap();
        assert_eq!(gaps(c.as_ref().unwrap()), Vec::<i64>::new());
    }

    /// A table made anew counts from 1 again: the poller starts over.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_table_made_anew_starts_over() {
        let pool = table_with([1, 2].into_iter()).await;
        let p = Poller::of(&pool);
        let mut c = Some(Cursor::new(500, 1));
        step(&p, &mut c).await.unwrap();
        assert!(c.is_none());
        let pool = table_with(std::iter::once(500)).await;
        let p = Poller::of(&pool);
        let mut c = Some(Cursor::new(500, 1));
        step(&p, &mut c).await.unwrap();
        assert!(c.is_some());
    }

    /// A poll of a database that never answers ends, and the next good one
    /// starts anew, so subscribers are told to resync.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_silent_database_does_not_stop_the_poller() {
        use crate::testkit::silent_proxy::SilentProxy;
        let Some(url) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
            return;
        };
        let proxy = SilentProxy::before(&url).await;
        let pool = Pool::connect_with_timeout(&proxy.url, Duration::from_secs(1))
            .await
            .expect("pool");
        ensure_events_table(&pool).await.expect("table");
        let p = Poller::of(&pool);
        let mut c = None;
        poll(&p, &mut c).await.unwrap();
        assert!(c.is_some());

        proxy.silence(true);
        let polled = tokio::time::timeout(Duration::from_secs(20), poll(&p, &mut c));
        assert!(polled.await.expect("the poll hangs").is_err());
        assert!(c.is_none(), "rows may be skipped without a resync");
        proxy.silence(false);
        poll(&p, &mut c).await.expect("the database is back");
        assert!(c.is_some());
    }

    /// The rows are delivered before the purge, so its failure is no failed poll.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_failed_purge_keeps_the_cursor() {
        let pool = table_with(1..=2).await;
        let now = pool.dialect().utc_now_plus_secs_sql("-86400");
        for sql in [
            format!("UPDATE {TABLE} SET created_at = {now}"),
            format!(
                "CREATE TRIGGER no_delete BEFORE DELETE ON {TABLE} \
                 BEGIN SELECT RAISE(ABORT, 'no right to delete'); END"
            ),
        ] {
            crate::sql::raw_execute_pool(&sql, Vec::new(), &pool)
                .await
                .expect("setup");
        }
        assert!(purge(&pool).await.is_err(), "the purge must fail here");
        let p = Poller::of(&pool);
        let mut c = Some(Cursor::new(0, 1));
        step(&p, &mut c).await.expect("a failed poll");
        assert_eq!(c.map(|c| (c.last, c.purge_due)), Some((2, false)));
    }
}
