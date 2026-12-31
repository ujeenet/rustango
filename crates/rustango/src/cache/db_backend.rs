//! A [`Cache`] backend that stores one row per key in the database.
//! The table is `cache_key`, `value` and `expires`,
//! with the same layout on PG, MySQL and SQLite. Expired rows are
//! removed on read, and one [`PURGE_BATCH`] of them every
//! [`DatabaseCache::purge_every`] writes.
//!
//! ## Quick start
//!
//! ```ignore
//! use std::sync::Arc;
//! use rustango::cache::{Cache, DatabaseCache};
//!
//! let cache = DatabaseCache::new(pool.clone(), "rustango_cache");
//! cache.ensure_table().await?;                  // one-time idempotent DDL
//! let cache: Arc<dyn Cache> = Arc::new(cache);
//! cache.set("greeting", "hello", None).await?;
//! ```
//!
//! ## Schema
//!
//! Same shape on every backend; only the column types vary so the
//! PRIMARY KEY survives across dialects:
//!
//! - Postgres: `cache_key TEXT PRIMARY KEY, value TEXT NOT NULL, expires BIGINT NOT NULL DEFAULT 0`
//! - MySQL:    `cache_key VARBINARY(255) PRIMARY KEY, value LONGTEXT NOT NULL, expires BIGINT NOT NULL DEFAULT 0`
//! - SQLite:   `cache_key TEXT PRIMARY KEY, value TEXT NOT NULL, expires INTEGER NOT NULL DEFAULT 0`
//!
//! `VARBINARY` makes MySQL compare keys byte for byte, as PG and SQLite do;
//! a default `VARCHAR` collation matched `user:1` to `User:1`.
//!
//! A key longer than 255 bytes is stored as its first 190 bytes plus
//! `#` and its SHA-256, so it fits MySQL's column and stays unique. A
//! shorter key that already ends that way is hashed too.
//!
//! `expires` holds Unix **milliseconds**; `0` means the entry never
//! expires. An entry is expired once now is *past* `expires`, not once
//! it reaches it — the same rule as [`super::InMemoryCache`] and
//! [`super::FileCache`]. A `get` or `exists` that lands on an expired
//! row deletes it and reports a miss.
//!
//! ## Inside an `atomic` block
//!
//! On the pool of an open block (a request under `atomic_requests`), reads
//! run in the block, writes are queued by
//! [`outside_atomic`](crate::sql::outside_atomic) and land when it ends,
//! rollback or not, and `incr`, `add`, `replace`, `delete_if`, `touch_if` and
//! the table DDL are refused: they would need a second connection while the block holds one. A cache on its
//! own pool is never affected.
//!
//! ## Why not a migration?
//!
//! The cache table does not follow the app's data. You can drop it,
//! recreate it, or keep it in another database. `migrate` creates the default
//! one, `rustango_cache`, in the single database or in each tenant, never in a
//! registry. For another name or place, [`DatabaseCache::ensure_table`] runs
//! `CREATE TABLE IF NOT EXISTS` at boot; `manage createcachetable` does the
//! same from the CLI.
//!
//! ## Under tenancy
//!
//! Build one on the tenant's pool, `DatabaseCache::new(tenant_pool,
//! "rustango_cache")`, and scope it with `CacheScope::for_tenant`. Workers use
//! only the tenants' databases: `run-workers` refuses to start when the cache
//! of [`super::configure_shared`] is in the registry's database.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

use super::{Cache, CacheError};
use crate::core::SqlValue;
use crate::sql::{
    DialectKind, ExecError, MaybeMyFromRow, MaybePgFromRow, MaybeSqliteFromRow, Pool,
};

/// Longest key stored as-is: MySQL's `VARBINARY(255)` column.
const MAX_RAW_KEY_BYTES: usize = 255;

/// Bytes of a long key kept ahead of its hash, so prefix deletes still reach it.
const HASHED_HEAD_BYTES: usize = MAX_RAW_KEY_BYTES - 1 - 64;

/// Most rows one [`DatabaseCache::purge_expired`] statement deletes.
pub const PURGE_BATCH: u64 = 1000;

/// Most keys one `get_many` statement reads: twice as many binds stay under every limit.
const GET_MANY_CHUNK: usize = 500;

/// Default for [`DatabaseCache::purge_every`]: one batch outpaces the writes between two.
pub const PURGE_EVERY: u32 = 256;

/// The `cache_key` column value: the key itself, or `{head}#{sha256 hex}`
/// when it is longer than [`MAX_RAW_KEY_BYTES`] or already ends like a hash,
/// so a raw key never equals a hashed one.
struct StoredKey(String);

impl StoredKey {
    fn new(key: &str) -> Self {
        use sha2::{Digest, Sha256};
        if key.len() <= MAX_RAW_KEY_BYTES && !ends_like_hash(key) {
            return Self(key.to_owned());
        }
        let digest = crate::hex::hex_encode(&Sha256::digest(key.as_bytes()));
        Self(format!("{}#{digest}", head(key)))
    }

    fn into_value(self) -> SqlValue {
        SqlValue::String(self.0)
    }
}

/// Whether `key` ends in `#` plus 64 lowercase hex, the hashed form's tail.
fn ends_like_hash(key: &str) -> bool {
    let b = key.as_bytes();
    b.len() >= 65
        && b[b.len() - 65] == b'#'
        && b[b.len() - 64..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

/// `s` cut to at most [`HASHED_HEAD_BYTES`], on a char boundary.
fn head(s: &str) -> &str {
    let mut end = HASHED_HEAD_BYTES.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The table `migrate` creates, and the CLI verbs' default.
pub(crate) const DEFAULT_TABLE: &str = crate::core::framework_table("rustango_cache");

/// The `expires` index of [`DEFAULT_TABLE`].
const DEFAULT_INDEXES: &[crate::sql::BootIndex] = &[crate::sql::BootIndex {
    name: "rustango_cache_expires_idx",
    columns: &["expires"],
    unique: false,
    partial: None,
}];

/// `CREATE TABLE` for the quoted name `table`.
fn table_ddl(dialect: &dyn crate::sql::Dialect, table: &str) -> String {
    let (key, value, expires) = match dialect.kind() {
        DialectKind::Postgres => ("TEXT", "TEXT", "BIGINT"),
        DialectKind::Mysql => ("VARBINARY(255)", "LONGTEXT", "BIGINT"),
        DialectKind::Sqlite => ("TEXT", "TEXT", "INTEGER"),
    };
    format!(
        "CREATE TABLE IF NOT EXISTS {table} (\
         cache_key {key} PRIMARY KEY, \
         value {value} NOT NULL, \
         expires {expires} NOT NULL DEFAULT 0\
         )"
    )
}

fn default_table_ddl(d: &dyn crate::sql::Dialect) -> String {
    table_ddl(d, &d.quote_ident(DEFAULT_TABLE))
}

// Locks, permits and stamps of a worker live in the tenant's own database, and
// a schema tenant's role may create no table itself.
inventory::submit! {
    crate::migrate::ensure::BootstrapTable {
        table: DEFAULT_TABLE,
        holder: crate::migrate::ensure::BootstrapHolder::Tenant,
        ensure: |pool| Box::pin(async move {
            crate::sql::run_ddl_idempotent(&default_table_ddl(pool.dialect()), pool).await?;
            crate::sql::ensure_indexes(pool, DEFAULT_TABLE, DEFAULT_INDEXES).await
        }),
        ddl: |d| {
            let indexes = DEFAULT_INDEXES.iter().map(|ix| ix.ddl(d, DEFAULT_TABLE));
            Ok(std::iter::once(default_table_ddl(d)).chain(indexes).collect())
        },
    }
}

/// Cache stored in a SQL table. Holds a [`Pool`] and a table name;
/// every operation runs one statement written for that dialect.
#[derive(Clone)]
pub struct DatabaseCache {
    pool: Pool,
    table: String,
    /// Writes between two purge batches; `0` never purges on write.
    purge_every: u32,
    sweep: Arc<super::Sweep>,
}

/// SQL for a row past its `expires` at the bound time `now`; at it, still live.
fn dead(expires: &str, now: &str) -> String {
    format!("{expires} <> 0 AND {expires} < {now}")
}

/// SQL for the opposite of [`dead`].
fn live(now: &str) -> String {
    format!("(expires = 0 OR expires >= {now})")
}

impl DatabaseCache {
    /// Build a cache writing to `table` on `pool`. Call
    /// [`Self::ensure_table`] once at startup to create the table.
    #[must_use]
    pub fn new(pool: Pool, table: impl Into<String>) -> Self {
        Self {
            pool,
            table: table.into(),
            purge_every: PURGE_EVERY,
            sweep: Arc::default(),
        }
    }

    /// Delete one [`PURGE_BATCH`] of expired rows every `writes` writes
    /// (default [`PURGE_EVERY`]), so keys nobody reads again do not pile up.
    /// `0` turns it off; then run [`Self::purge_expired`] on a schedule.
    #[must_use]
    pub fn purge_every(mut self, writes: u32) -> Self {
        self.purge_every = writes;
        self
    }

    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    /// The configured table name.
    #[must_use]
    pub fn table(&self) -> &str {
        &self.table
    }

    // Inside an `atomic` block on the cache's own pool, the cache never takes
    // a second connection while the block holds one: reads join the block,
    // writes are queued until it ends, and writes whose result is needed now
    // are refused. Its writes so never roll back with the block.

    /// Run a write; `Ok(None)` when queued by [`crate::sql::outside_atomic`].
    async fn write(&self, sql: String, binds: Vec<SqlValue>) -> Result<Option<u64>, ExecError> {
        if !crate::sql::in_block(&self.pool) {
            return crate::sql::raw_execute_pool(&sql, binds, &self.pool)
                .await
                .map(Some);
        }
        let pool = self.pool.clone();
        crate::sql::outside_atomic(
            async move { crate::sql::raw_execute_pool(&sql, binds, &pool).await },
        )
        .await
    }

    /// Run a read; in a block, in a savepoint so a failure cannot abort it.
    async fn read<T>(&self, sql: &str, binds: Vec<SqlValue>) -> Result<Vec<T>, ExecError>
    where
        T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
    {
        let read = crate::sql::raw_query_pool(sql, binds, &self.pool);
        crate::sql::caught(&self.pool, read).await
    }

    /// Refuse `op`, which needs its result at once, inside a block on the pool.
    fn refuse_in_block(&self, op: &'static str) -> Result<(), CacheError> {
        crate::sql::refuse_in_block(
            &self.pool,
            op,
            "the cache's writes must outlive the block; give the cache its own pool",
        )
        .map_err(|e| CacheError::Refused(e.to_string()))
    }

    /// Create the cache table if it is missing. Safe to call at every
    /// boot.
    ///
    /// # Errors
    /// [`CacheError::Connection`] when the table DDL fails, for example on a
    /// permission problem. A failed `expires` index only logs a warning.
    pub async fn ensure_table(&self) -> Result<(), CacheError> {
        self.refuse_in_block("DatabaseCache::ensure_table")?;
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let sql = table_ddl(dialect, &table);
        // PG's `IF NOT EXISTS` is not atomic: a racing boot loses on a catalog row.
        crate::migrate::ensure::run_statements(&self.pool, std::slice::from_ref(&sql))
            .await
            .map_err(|e| CacheError::Connection(format!("ensure_table: {e}")))?;
        // `purge_expired` scans by `expires`; existing tables get it too.
        let mut index = dialect.quote_ident(&self.expires_index());
        let guard = if dialect.supports_create_index_if_not_exists() {
            "IF NOT EXISTS "
        } else {
            ""
        };
        // SQLite puts the schema on the index name and takes a bare table.
        let mut on = table;
        if let (DialectKind::Sqlite, (Some(schema), bare)) =
            (dialect.kind(), crate::sql::split_qualified(&self.table))
        {
            index = format!("{}.{index}", dialect.quote_ident(schema));
            on = dialect.quote_ident(bare);
        }
        // Best effort: a non-owner PG role or a MySQL role without INDEX still gets a cache.
        let ddl = format!("CREATE INDEX {guard}{index} ON {on} (expires)");
        if let Err(e) = crate::sql::run_ddl_idempotent(&ddl, &self.pool).await {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    target: "rustango::cache",
                    table = %self.table,
                    error = %e,
                    "DatabaseCache: could not create the expires index; purge_expired will scan the table"
                );
            }
        }
        Ok(())
    }

    /// Name of the `expires` index. Postgres index names are per schema, so it carries the table.
    /// A long table name is cut and hashed to stay under PG's 63 and MySQL's 64 bytes.
    #[doc(hidden)]
    #[must_use]
    pub fn expires_index(&self) -> String {
        use crate::core::MAX_IDENT;
        // An index lives in its table's schema: name it from the bare table.
        let table = crate::sql::split_qualified(&self.table).1;
        let plain = format!("{table}_expires_idx");
        if plain.len() <= MAX_IDENT {
            return plain;
        }
        use sha2::{Digest, Sha256};
        let mut head = 40;
        while !table.is_char_boundary(head) {
            head -= 1;
        }
        let digest = crate::hex::hex_encode(&Sha256::digest(table.as_bytes()));
        format!("{}_{}_exp", &table[..head], &digest[..8])
    }

    /// Drop the cache table. Handy in tests. In production, run it
    /// from a manage verb rather than from app code.
    ///
    /// # Errors
    /// [`CacheError::Connection`] when the statement fails.
    pub async fn drop_table(&self) -> Result<(), CacheError> {
        self.refuse_in_block("DatabaseCache::drop_table")?;
        let table = crate::sql::quote_qualified(self.pool.dialect(), &self.table);
        let sql = format!("DROP TABLE IF EXISTS {table}");
        crate::sql::raw_execute_pool(&sql, vec![], &self.pool)
            .await
            .map_err(|e| CacheError::Connection(format!("drop_table: {e}")))?;
        Ok(())
    }

    /// Delete every expired row now. `get` and `exists` already clean
    /// up rows they touch, so run this on a schedule to reclaim space
    /// from keys nobody reads.
    ///
    /// Returns the number of rows deleted. Rows with `expires = 0`
    /// have no TTL and are never touched. Deletes in batches of
    /// [`PURGE_BATCH`] rows, so no one statement holds locks on the whole table.
    ///
    /// # Errors
    /// [`CacheError::Connection`] when a DELETE fails.
    pub async fn purge_expired(&self) -> Result<u64, CacheError> {
        let now = Self::now_unix_ms();
        let mut total = 0;
        loop {
            let n = self.purge_batch(now).await?;
            total += n;
            if n < PURGE_BATCH {
                return Ok(total);
            }
        }
    }

    /// One DELETE of at most [`PURGE_BATCH`] rows expired before `now`.
    async fn purge_batch(&self, now: i64) -> Result<u64, CacheError> {
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let p1 = dialect.placeholder(1);
        // Keep no-TTL rows. Use the same clock as `get`/`set` so both
        // agree on what "expired" means.
        let expired = dead("expires", &p1);
        let batch = usize::try_from(PURGE_BATCH).unwrap_or(usize::MAX);
        let sql =
            crate::sql::delete_batch_sql(dialect, &table, "cache_key", &expired, "expires", batch);
        self.write(sql, vec![SqlValue::I64(now)])
            .await
            .map(Option::unwrap_or_default)
            .map_err(|e| CacheError::Connection(format!("purge_expired: {e}")))
    }

    /// Every `purge_every` writes, one purge batch. Best effort: a failure only skips it.
    async fn after_write(&self) {
        let n = self.sweep.writes.fetch_add(1, Ordering::Relaxed);
        if self.purge_every == 0 || n % self.purge_every != self.purge_every - 1 {
            return;
        }
        let Some(_turn) = self.sweep.try_begin() else {
            return;
        };
        let _ = self.purge_batch(Self::now_unix_ms()).await;
    }

    /// Drop `key` only if it is still expired, so a `set` racing the
    /// read is not lost.
    async fn delete_if_expired(&self, key: &str) -> Result<u64, CacheError> {
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let (p1, p2) = (dialect.placeholder(1), dialect.placeholder(2));
        let sql = format!(
            "DELETE FROM {table} WHERE cache_key = {p1} AND {}",
            dead("expires", &p2)
        );
        let binds = vec![
            StoredKey::new(key).into_value(),
            SqlValue::I64(Self::now_unix_ms()),
        ];
        self.write(sql, binds)
            .await
            .map(Option::unwrap_or_default)
            .map_err(|e| CacheError::Connection(format!("get: {e}")))
    }

    /// Unix epoch in **milliseconds**. Seconds are too coarse: a
    /// `set` at `HH:MM:SS.999` read back 2 ms later would truncate to
    /// two different seconds, so a 1-second TTL looked expired at
    /// once.
    fn now_unix_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }

    /// `>`, not `>=`, so an entry lives its full stated duration.
    /// The other backends and `purge_expired` use `>` as well.
    fn expired(expires: i64) -> bool {
        expires != 0 && Self::now_unix_ms() > expires
    }

    fn expires_for(ttl: Option<Duration>) -> i64 {
        ttl.map(|d| {
            let ms = i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
            Self::now_unix_ms().saturating_add(ms)
        })
        .unwrap_or(0)
    }
}

impl DatabaseCache {
    /// One upsert, so parallel callers never lose a count. The TTL
    /// is set on insert only; an expired or non-i64 value restarts at `by`.
    /// Overflow is an error, not a saturation: PG and MySQL raise it.
    /// `None`, and no change, when the result would pass `max`.
    async fn add_within(
        &self,
        key: &str,
        by: i64,
        max: Option<i64>,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        self.refuse_in_block("DatabaseCache::incr")?;
        // A new row starts at `by`.
        if max.is_some_and(|max| by > max) {
            return Ok(None);
        }
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let (p1, p2, p3, p4, p5, p6, p7) = (
            dialect.placeholder(1),
            dialect.placeholder(2),
            dialect.placeholder(3),
            dialect.placeholder(4),
            dialect.placeholder(5),
            dialect.placeholder(6),
            dialect.placeholder(7),
        );
        let now = Self::now_unix_ms();
        // Binds in text order: MySQL and SQLite are positional.
        let mut binds = vec![
            StoredKey::new(key).into_value(),
            SqlValue::String(by.to_string()),
            SqlValue::I64(Self::expires_for(ttl)),
            SqlValue::I64(now),
            SqlValue::I64(now),
        ];
        let err = |e: ExecError| {
            if is_out_of_range(&e) {
                return super::incr_overflow();
            }
            CacheError::Connection(format!("incr: {e}"))
        };
        let mysql = dialect.kind() == DialectKind::Mysql;
        let excluded = |col: &str| {
            if mysql {
                format!("VALUES({col})")
            } else {
                format!("EXCLUDED.{col}")
            }
        };
        let (new_value, new_expires) = (excluded("value"), excluded("expires"));
        let expires_col = format!("{table}.expires");
        let expired = |p: &str| dead(&expires_col, p);
        // A strict-mode MySQL CAST of a non-integer is an error, not 0, so
        // only text inside the i64 range is cast; CASE fixes the order.
        // Only the exact `i64` text counts, as `counter_value` and SQLite's
        // round-trip check below.
        // MySQL's `$` also matches before a final line break, so its last
        // character must be a digit too.
        let in_i64 = |matches: &str, wide: &str| {
            let last_digit = if mysql {
                format!(" AND RIGHT({table}.value, 1) REGEXP '[0-9]'")
            } else {
                String::new()
            };
            format!(
                "NOT (CASE WHEN {table}.value {matches} '^(0|-?[1-9][0-9]{{0,18}})$'{last_digit} \
                 THEN CAST({table}.value AS {wide}) BETWEEN {} AND {} ELSE FALSE END)",
                i64::MIN,
                i64::MAX
            )
        };
        let (not_int, int) = match dialect.kind() {
            DialectKind::Mysql => (in_i64("REGEXP", "DECIMAL(20,0)"), "SIGNED"),
            DialectKind::Postgres => (in_i64("~", "NUMERIC"), "BIGINT"),
            DialectKind::Sqlite => (
                format!("CAST(CAST({table}.value AS INTEGER) AS TEXT) <> {table}.value"),
                "INTEGER",
            ),
        };
        let text = if mysql { "CHAR" } else { "TEXT" };
        // MySQL applies the assignments left to right, so `value` goes
        // first while `expires` still holds the old row's value.
        let set = format!(
            "value = CASE WHEN ({}) OR {not_int} THEN {new_value} \
             ELSE CAST(CAST({table}.value AS {int}) + CAST({new_value} AS {int}) AS {text}) END, \
             expires = CASE WHEN {} THEN {new_expires} ELSE {table}.expires END",
            expired(&p4),
            expired(&p5),
        );
        let insert =
            format!("INSERT INTO {table} (cache_key, value, expires) VALUES ({p1}, {p2}, {p3})");
        self.after_write().await;
        let value: String = if dialect.kind() == DialectKind::Mysql {
            // No RETURNING: read back in the same transaction, which still
            // holds the row lock the upsert took.
            // The cache's own transaction: it never rolls back with a caller.
            let mut tx = crate::sql::own_transaction(&self.pool).await.map_err(err)?;
            let done = crate::sql::raw_execute_tx(
                &format!("{insert} ON DUPLICATE KEY UPDATE {set}"),
                binds,
                &mut tx,
            )
            .await;
            match done {
                // A sum past i64 is past any `max` too.
                Err(e) if max.is_some() && is_out_of_range(&e) => return Ok(None),
                done => done.map_err(err)?,
            };
            let rows: Vec<(String,)> = crate::sql::raw_query_tx(
                &format!("SELECT value FROM {table} WHERE cache_key = {p1}"),
                vec![StoredKey::new(key).into_value()],
                &mut tx,
            )
            .await
            .map_err(err)?;
            let value = rows.into_iter().next().map(|(v,)| v).unwrap_or_default();
            // The upsert's row lock hides the higher count until the rollback.
            if max.is_some_and(|max| value.parse::<i64>().is_ok_and(|v| v > max)) {
                tx.rollback().await.map_err(|e| err(e.into()))?;
                return Ok(None);
            }
            tx.commit().await.map_err(|e| err(e.into()))?;
            value
        } else {
            // SQLite turns an overflowing sum into a REAL; skip that update
            // instead, and report it as PG and MySQL do.
            let guard = if let Some(max) = max {
                // The highest value `by` still fits on; the sum could overflow.
                let room = max.saturating_sub(by);
                binds.extend([SqlValue::I64(now), SqlValue::I64(room)]);
                // CASE fixes the order: PG may run the CAST of an OR first.
                format!(
                    " WHERE CASE WHEN ({}) OR {not_int} THEN 1 = 1 ELSE \
                     CAST({table}.value AS {int}) <= {p7} END",
                    expired(&p6)
                )
            } else if dialect.kind() == DialectKind::Sqlite {
                binds.push(SqlValue::I64(now));
                format!(
                    " WHERE ({}) OR {not_int} OR typeof(CAST({table}.value AS INTEGER) + \
                     CAST({new_value} AS INTEGER)) = 'integer'",
                    expired(&p6)
                )
            } else {
                String::new()
            };
            let rows: Vec<(String,)> = crate::sql::raw_query_pool(
                &format!(
                    "{insert} ON CONFLICT (cache_key) DO UPDATE SET {set}{guard} RETURNING value"
                ),
                binds,
                &self.pool,
            )
            .await
            .map_err(err)?;
            let Some((v,)) = rows.into_iter().next() else {
                return if max.is_some() {
                    Ok(None)
                } else {
                    Err(super::incr_overflow())
                };
            };
            v
        };
        value
            .parse()
            .map(Some)
            .map_err(|_| CacheError::Connection(format!("incr: non-integer result {value:?}")))
    }
}

#[async_trait]
impl Cache for DatabaseCache {
    fn as_database(&self) -> Option<&DatabaseCache> {
        Some(self)
    }

    async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let p1 = dialect.placeholder(1);
        let sql = format!("SELECT value, expires FROM {table} WHERE cache_key = {p1} LIMIT 1");
        let rows: Vec<(String, i64)> = self
            .read(&sql, vec![StoredKey::new(key).into_value()])
            .await
            .map_err(|e| CacheError::Connection(format!("get: {e}")))?;
        let Some((value, expires)) = rows.into_iter().next() else {
            return Ok(None);
        };
        if Self::expired(expires) {
            let _ = self.delete_if_expired(key).await;
            return Ok(None);
        }
        Ok(Some(value))
    }

    /// One statement per `GET_MANY_CHUNK` keys; a `CASE` names each row's key,
    /// since MySQL's `VARBINARY` key does not decode as text.
    async fn get_many(&self, keys: &[&str]) -> Result<HashMap<String, String>, CacheError> {
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let mut out = HashMap::with_capacity(keys.len());
        for chunk in keys.chunks(GET_MANY_CHUNK) {
            let n = chunk.len();
            let whens: String = (1..=n)
                .map(|i| format!(" WHEN {} THEN '{}'", dialect.placeholder(i), i - 1))
                .collect();
            let ins: Vec<String> = (n + 1..=2 * n).map(|i| dialect.placeholder(i)).collect();
            let sql = format!(
                "SELECT CASE cache_key{whens} END, value, expires FROM {table} \
                 WHERE cache_key IN ({})",
                ins.join(", ")
            );
            let stored: Vec<SqlValue> = chunk
                .iter()
                .map(|k| StoredKey::new(k).into_value())
                .collect();
            let binds = [stored.clone(), stored].concat();
            let rows: Vec<(String, String, i64)> = self
                .read(&sql, binds)
                .await
                .map_err(|e| CacheError::Connection(format!("get_many: {e}")))?;
            for (at, value, expires) in rows {
                let Some(key) = at.parse::<usize>().ok().and_then(|i| chunk.get(i)) else {
                    continue;
                };
                if Self::expired(expires) {
                    let _ = self.delete_if_expired(key).await;
                } else {
                    out.insert((*key).to_owned(), value);
                }
            }
        }
        Ok(out)
    }

    async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<(), CacheError> {
        super::check_text(value)?;
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let p1 = dialect.placeholder(1);
        let p2 = dialect.placeholder(2);
        let p3 = dialect.placeholder(3);
        let expires = Self::expires_for(ttl);
        // Per-dialect upsert. MySQL has no ON CONFLICT clause.
        let sql = match dialect.kind() {
            DialectKind::Mysql => format!(
                "INSERT INTO {table} (cache_key, value, expires) \
                 VALUES ({p1}, {p2}, {p3}) \
                 ON DUPLICATE KEY UPDATE value = VALUES(value), expires = VALUES(expires)"
            ),
            DialectKind::Postgres | DialectKind::Sqlite => format!(
                "INSERT INTO {table} (cache_key, value, expires) \
                 VALUES ({p1}, {p2}, {p3}) \
                 ON CONFLICT (cache_key) DO UPDATE SET value = EXCLUDED.value, expires = EXCLUDED.expires"
            ),
        };
        self.write(
            sql,
            vec![
                StoredKey::new(key).into_value(),
                SqlValue::String(value.to_owned()),
                SqlValue::I64(expires),
            ],
        )
        .await
        .map_err(|e| CacheError::Connection(format!("set: {e}")))?;
        self.after_write().await;
        Ok(())
    }

    /// Atomic set-if-absent. `DistributedLock` needs this: the trait
    /// default checks and then writes, so two racers could both get
    /// `Ok(true)` and both run the guarded body.
    ///
    /// An expired row must still be takeable, so this is not a plain
    /// `INSERT`. It takes the row when it is absent *or* expired, and
    /// says whether it did. A row with `expires = 0` never expires, so
    /// a live permanent entry is never stolen.
    ///
    /// The database does the test-and-set under row locks, so exactly
    /// one racer wins: once the winner moves `expires` forward, the
    /// loser's `WHERE` no longer matches.
    async fn add(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        super::check_text(value)?;
        self.refuse_in_block("DatabaseCache::add")?;
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let p1 = dialect.placeholder(1);
        let p2 = dialect.placeholder(2);
        let p3 = dialect.placeholder(3);
        let p4 = dialect.placeholder(4);
        let expires = Self::expires_for(ttl);
        let now = Self::now_unix_ms();

        // Bind args in the order the placeholders appear in the text.
        // MySQL and SQLite use positional `?`. Postgres' `$n` would
        // accept any order, which is how a MySQL-only mismatch hides
        // until a MySQL test runs.
        if dialect.kind() == DialectKind::Mysql {
            // MySQL's `ON DUPLICATE KEY UPDATE` takes no WHERE, so
            // this needs two statements. Still race-free: the INSERT
            // covers the absent case, and the UPDATE's own predicate
            // is the compare-and-swap for the expired one.
            let inserted = crate::sql::raw_execute_pool(
                &format!(
                    "INSERT IGNORE INTO {table} (cache_key, value, expires) \
                     VALUES ({p1}, {p2}, {p3})"
                ),
                vec![
                    StoredKey::new(key).into_value(),
                    SqlValue::String(value.to_owned()),
                    SqlValue::I64(expires),
                ],
                &self.pool,
            )
            .await
            .map_err(|e| CacheError::Connection(format!("add: {e}")))?;
            if inserted == 1 {
                self.after_write().await;
                return Ok(true);
            }
            let took = crate::sql::raw_execute_pool(
                &format!(
                    "UPDATE {table} SET value = {p1}, expires = {p2} \
                     WHERE cache_key = {p3} AND {}",
                    dead("expires", &p4)
                ),
                vec![
                    SqlValue::String(value.to_owned()),
                    SqlValue::I64(expires),
                    StoredKey::new(key).into_value(),
                    SqlValue::I64(now),
                ],
                &self.pool,
            )
            .await
            .map_err(|e| CacheError::Connection(format!("add: {e}")))?;
            if took == 1 {
                self.after_write().await;
            }
            return Ok(took == 1);
        }

        // Postgres and SQLite support `ON CONFLICT … DO UPDATE …
        // WHERE`, so one statement does it: insert, or overwrite only
        // an expired row. A failed predicate writes nothing and
        // reports 0 rows.
        let took = crate::sql::raw_execute_pool(
            &format!(
                "INSERT INTO {table} (cache_key, value, expires) \
                 VALUES ({p1}, {p2}, {p3}) \
                 ON CONFLICT (cache_key) DO UPDATE \
                 SET value = EXCLUDED.value, expires = EXCLUDED.expires \
                 WHERE {}",
                dead(&format!("{table}.expires"), &p4)
            ),
            // Textual placeholder order; see the note above.
            vec![
                StoredKey::new(key).into_value(),
                SqlValue::String(value.to_owned()),
                SqlValue::I64(expires),
                SqlValue::I64(now),
            ],
            &self.pool,
        )
        .await
        .map_err(|e| CacheError::Connection(format!("add: {e}")))?;
        if took == 1 {
            self.after_write().await;
        }
        Ok(took == 1)
    }

    async fn incr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        self.add_within(key, by, None, ttl)
            .await?
            .ok_or_else(super::incr_overflow)
    }

    async fn incr_within(
        &self,
        key: &str,
        by: u32,
        max: i64,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        self.add_within(key, i64::from(by), Some(max), ttl).await
    }

    /// One `UPDATE` of a live row, so a racing `delete` stays deleted.
    async fn replace(
        &self,
        key: &str,
        value: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        super::check_text(value)?;
        self.refuse_in_block("DatabaseCache::replace")?;
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let [p1, p2, p3, p4] = [1, 2, 3, 4].map(|i| dialect.placeholder(i));
        let sql = format!(
            "UPDATE {table} SET value = {p1}, expires = {p2} \
             WHERE cache_key = {p3} AND {}",
            live(&p4)
        );
        // Binds in text order: MySQL and SQLite are positional.
        let binds = vec![
            SqlValue::String(value.to_owned()),
            SqlValue::I64(Self::expires_for(ttl)),
            StoredKey::new(key).into_value(),
            SqlValue::I64(Self::now_unix_ms()),
        ];
        let n = crate::sql::raw_execute_pool(&sql, binds, &self.pool)
            .await
            .map_err(|e| CacheError::Connection(format!("replace: {e}")))?;
        self.after_write().await;
        Ok(n == 1)
    }

    /// One `UPDATE` of a live row. Inside a block on the cache's pool: whether
    /// the row is live now, and the `UPDATE` queued.
    async fn touch(&self, key: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        let live_now = crate::sql::in_block(&self.pool) && self.get(key).await?.is_some();
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let (p1, p2, p3) = (
            dialect.placeholder(1),
            dialect.placeholder(2),
            dialect.placeholder(3),
        );
        let sql = format!(
            "UPDATE {table} SET expires = {p1} \
             WHERE cache_key = {p2} AND {}",
            live(&p3)
        );
        // Binds in text order: MySQL and SQLite are positional.
        let binds = vec![
            SqlValue::I64(Self::expires_for(ttl)),
            StoredKey::new(key).into_value(),
            SqlValue::I64(Self::now_unix_ms()),
        ];
        let n = self
            .write(sql, binds)
            .await
            .map_err(|e| CacheError::Connection(format!("touch: {e}")))?;
        Ok(n.map_or(live_now, |n| n == 1))
    }

    /// One `DELETE` that checks the value too, so it never removes a newer one.
    async fn delete_if(&self, key: &str, expected: &str) -> Result<bool, CacheError> {
        super::check_text(expected)?;
        self.refuse_in_block("DatabaseCache::delete_if")?;
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let [p1, p2, p3] = [1, 2, 3].map(|i| dialect.placeholder(i));
        let same = dialect.exact_text_eq("value", &p2);
        let sql = format!(
            "DELETE FROM {table} WHERE cache_key = {p1} AND {same} \
             AND {}",
            live(&p3)
        );
        let binds = vec![
            StoredKey::new(key).into_value(),
            SqlValue::String(expected.to_owned()),
            SqlValue::I64(Self::now_unix_ms()),
        ];
        let n = crate::sql::raw_execute_pool(&sql, binds, &self.pool)
            .await
            .map_err(|e| CacheError::Connection(format!("delete_if: {e}")))?;
        Ok(n == 1)
    }

    /// One `UPDATE` of a live row that still holds `expected`.
    async fn touch_if(
        &self,
        key: &str,
        expected: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        super::check_text(expected)?;
        self.refuse_in_block("DatabaseCache::touch_if")?;
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let [p1, p2, p3, p4] = [1, 2, 3, 4].map(|i| dialect.placeholder(i));
        let same = dialect.exact_text_eq("value", &p3);
        let sql = format!(
            "UPDATE {table} SET expires = {p1} WHERE cache_key = {p2} AND {same} \
             AND {}",
            live(&p4)
        );
        // Binds in text order: MySQL and SQLite are positional.
        let binds = vec![
            SqlValue::I64(Self::expires_for(ttl)),
            StoredKey::new(key).into_value(),
            SqlValue::String(expected.to_owned()),
            SqlValue::I64(Self::now_unix_ms()),
        ];
        let n = crate::sql::raw_execute_pool(&sql, binds, &self.pool)
            .await
            .map_err(|e| CacheError::Connection(format!("touch_if: {e}")))?;
        Ok(n == 1)
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let p1 = dialect.placeholder(1);
        let sql = format!("DELETE FROM {table} WHERE cache_key = {p1}");
        self.write(sql, vec![StoredKey::new(key).into_value()])
            .await
            .map_err(|e| CacheError::Connection(format!("delete: {e}")))?;
        Ok(())
    }

    async fn exists(&self, key: &str) -> Result<bool, CacheError> {
        Ok(self.get(key).await?.is_some())
    }

    async fn clear(&self) -> Result<(), CacheError> {
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let sql = format!("DELETE FROM {table}");
        self.write(sql, vec![])
            .await
            .map_err(|e| CacheError::Connection(format!("clear: {e}")))?;
        Ok(())
    }

    /// Prefix delete with `LIKE 'prefix%'`. The keys are a real
    /// column, so no whole-table clear is needed.
    ///
    /// `%` and `_` are LIKE wildcards, so a prefix containing either
    /// has to be escaped or it would sweep a neighbour's rows.
    ///
    /// The escape character is **`!`, not `\`**. A backslash is not
    /// portable: `ESCAPE '\'` is a syntax error on MySQL but valid on
    /// Postgres. `!` needs no escaping on any of the three, so one
    /// statement works everywhere.
    ///
    /// SQLite's `LIKE` ignores ASCII case, so it matches with
    /// `instr(..) = 1` instead; the prefix stays exact on every backend.
    async fn delete_prefix(&self, prefix: &str) -> Result<(), CacheError> {
        let dialect = self.pool.dialect();
        let table = crate::sql::quote_qualified(dialect, &self.table);
        let p = dialect.placeholder(1);
        // Use the crate-wide escaper so the escape character cannot
        // drift between the cache and the ORM's LIKE lookups.
        // A hashed key keeps only its head, so a longer prefix matches on that
        // head: this may drop extra entries, never fewer.
        let (sql, arg) = if dialect.kind() == DialectKind::Sqlite {
            (
                format!("DELETE FROM {table} WHERE instr(cache_key, {p}) = 1"),
                head(prefix).to_owned(),
            )
        } else {
            (
                format!(
                    "DELETE FROM {table} WHERE cache_key LIKE {p}{}",
                    crate::core::LIKE_ESCAPE_CLAUSE
                ),
                format!("{}%", crate::core::escape_like(head(prefix))),
            )
        };
        self.write(sql, vec![SqlValue::String(arg)])
            .await
            .map_err(|e| CacheError::Connection(format!("delete_prefix: {e}")))?;
        Ok(())
    }
}

/// SQLSTATE 22003: PG and MySQL refuse a BIGINT sum past the i64 range.
fn is_out_of_range(e: &ExecError) -> bool {
    matches!(
        e,
        ExecError::Driver(sqlx::Error::Database(db))
            if db.code().as_deref() == Some("22003")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No TTL means `expires = 0`, which never expires.
    #[test]
    fn expires_for_zero_when_no_ttl() {
        assert_eq!(DatabaseCache::expires_for(None), 0);
    }

    /// `migrate` makes the very table and index `ensure_table` would.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn migrate_makes_the_default_table() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        crate::migrate::ensure::ensure_tenant_bootstrap_tables(&pool)
            .await
            .unwrap();
        let cache = DatabaseCache::new(pool.clone(), DEFAULT_TABLE);
        assert_eq!(cache.expires_index(), DEFAULT_INDEXES[0].name);
        assert!(cache.add("k", "v", None).await.unwrap());
        cache.ensure_table().await.unwrap();
        let names = crate::sql::index_names(&pool, DEFAULT_TABLE).await.unwrap();
        assert!(names.contains(DEFAULT_INDEXES[0].name), "{names:?}");
    }

    /// The expired-read cleanup must spare a value a racing `set` just wrote.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn expired_cleanup_spares_a_fresh_value() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let cache = DatabaseCache::new(pool, "c");
        cache.ensure_table().await.unwrap();
        cache.set("k", "fresh", None).await.unwrap();
        assert_eq!(cache.delete_if_expired("k").await.unwrap(), 0);
        cache
            .set("k", "fresh", Some(Duration::from_secs(60)))
            .await
            .unwrap();
        assert_eq!(cache.delete_if_expired("k").await.unwrap(), 0);
        assert_eq!(cache.get("k").await.unwrap().as_deref(), Some("fresh"));
        cache
            .set("k", "old", Some(Duration::from_millis(1)))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(cache.delete_if_expired("k").await.unwrap(), 1);
    }

    #[test]
    fn short_keys_are_stored_unchanged() {
        let k = "x".repeat(MAX_RAW_KEY_BYTES);
        assert_eq!(StoredKey::new(&k).0, k);
    }

    #[test]
    fn long_keys_fit_the_column_and_stay_distinct() {
        // Multi-byte chars around the cut must not split a char.
        let base = "é".repeat(200);
        let a = StoredKey::new(&format!("{base}a")).0;
        let b = StoredKey::new(&format!("{base}b")).0;
        assert!(a.len() <= MAX_RAW_KEY_BYTES, "{}", a.len());
        assert_ne!(a, b);
        assert!(a.starts_with(head(&base)));
    }

    #[test]
    fn a_raw_key_never_equals_a_hashed_one() {
        let long = "x".repeat(300);
        let hashed = StoredKey::new(&long).0;
        assert!(hashed.len() <= MAX_RAW_KEY_BYTES);
        // Writing the hashed form as a raw key must not reach the long key's row.
        assert_ne!(StoredKey::new(&hashed).0, hashed);
    }

    #[test]
    fn expires_for_offsets_from_now() {
        // A 60-second TTL adds 60_000 ms to the clock reading.
        let before = DatabaseCache::now_unix_ms();
        let ts = DatabaseCache::expires_for(Some(Duration::from_secs(60)));
        let after = DatabaseCache::now_unix_ms();
        assert!(
            ts >= before + 60_000 && ts <= after + 60_000,
            "expected expires in [{before}+60_000, {after}+60_000], got {ts}"
        );
    }

    /// At its expiry a key is still live, for `add` as for every other method.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn add_does_not_take_a_key_at_its_expiry() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let cache = DatabaseCache::new(pool, "c");
        cache.ensure_table().await.unwrap();
        let mut same_ms = 0;
        for i in 0..500 {
            let (key, start) = (format!("k{i}"), DatabaseCache::now_unix_ms());
            assert!(cache.add(&key, "a", Some(Duration::ZERO)).await.unwrap());
            let taken = cache.add(&key, "b", None).await.unwrap();
            if DatabaseCache::now_unix_ms() == start {
                same_ms += 1;
                assert!(!taken, "taken while `touch_if` still sees it live");
            }
        }
        assert!(same_ms > 0, "no pair ran within one millisecond");
    }
}
