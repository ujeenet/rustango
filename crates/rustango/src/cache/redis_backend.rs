//! Redis cache backend: [`RedisCache`].
//!
//! Built on `redis::aio::ConnectionManager`, which keeps one
//! multiplexed async connection and reconnects on its own.
//!
//! ## Usage
//!
//! ```ignore
//! use rustango::cache::redis_backend::RedisCache;
//! use rustango::cache::{Cache, BoxedCache};
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! let cache: BoxedCache = Arc::new(
//!     RedisCache::new("redis://127.0.0.1/").await?
//! );
//! cache.set("key", "value", Some(Duration::from_secs(300))).await?;
//! ```

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use redis::AsyncCommands;

use super::{Cache, CacheError};

/// Retries after a failed connect attempt, each at most a ~1 s (jittered) wait.
const CONNECT_RETRIES: usize = 2;
const RETRY_MAX_DELAY: Duration = Duration::from_secs(1);

/// How long one connect attempt and one command may take. Never unbounded:
/// a stalled Redis would hang every cache call for minutes of TCP retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RedisTimeouts {
    /// One connect attempt, handshake included. Up to three attempts are made.
    pub connect: Duration,
    /// One command, from send to reply.
    pub response: Duration,
}

impl RedisTimeouts {
    /// Connect within `connect`, answer within `response`.
    #[must_use]
    pub const fn new(connect: Duration, response: Duration) -> Self {
        Self { connect, response }
    }
}

impl Default for RedisTimeouts {
    /// 5 s to connect, 2 s per command.
    fn default() -> Self {
        Self::new(Duration::from_secs(5), Duration::from_secs(2))
    }
}

/// By default redis doubles the wait between 6 retries, and a call waits on
/// the reconnect: a long stall per outage.
fn manager_config(timeouts: RedisTimeouts) -> redis::aio::ConnectionManagerConfig {
    redis::aio::ConnectionManagerConfig::new()
        .set_connection_timeout(Some(timeouts.connect))
        .set_response_timeout(Some(timeouts.response))
        .set_number_of_retries(CONNECT_RETRIES)
        .set_max_delay(RETRY_MAX_DELAY)
}

/// Async cache backed by Redis.
///
/// Values are UTF-8 strings, or raw bytes through `set_bytes`.
/// A TTL becomes `SET PX`.
pub struct RedisCache {
    conn: redis::aio::ConnectionManager,
    default_ttl: Option<Duration>,
}

impl RedisCache {
    /// Connect to Redis at `url` (e.g. `"redis://127.0.0.1/"`) with no
    /// default TTL.
    ///
    /// # Errors
    /// [`CacheError::Connection`] when the initial connection fails.
    pub async fn new(url: &str) -> Result<Self, CacheError> {
        Self::with_default_ttl(url, None).await
    }

    /// Connect to Redis with a default TTL applied to every `set` call
    /// that passes `ttl = None`.
    ///
    /// # Errors
    /// [`CacheError::Connection`] when the initial connection fails.
    pub async fn with_default_ttl(
        url: &str,
        default_ttl: Option<Duration>,
    ) -> Result<Self, CacheError> {
        Self::with_timeouts(url, default_ttl, RedisTimeouts::default()).await
    }

    /// [`Self::with_default_ttl`] with explicit connect and response timeouts.
    ///
    /// # Errors
    /// [`CacheError::Connection`] when the initial connection fails or times out.
    pub async fn with_timeouts(
        url: &str,
        default_ttl: Option<Duration>,
        timeouts: RedisTimeouts,
    ) -> Result<Self, CacheError> {
        let client = redis::Client::open(url).map_err(|e| CacheError::Connection(e.to_string()))?;
        let conn = redis::aio::ConnectionManager::new_with_config(client, manager_config(timeouts))
            .await
            .map_err(|e| CacheError::Connection(e.to_string()))?;
        Ok(Self { conn, default_ttl })
    }

    /// In milliseconds, as `PX`/`PEXPIRE` take it: whole seconds cut a
    /// 1500 ms TTL to 1 s.
    fn effective_ttl_ms(&self, ttl: Option<Duration>) -> Option<u64> {
        ttl.or(self.default_ttl).map(ttl_ms)
    }
}

/// Redis adds now to the TTL and rejects a sum past `i64::MAX`, so cap well below it.
const MAX_TTL_MS: u64 = i64::MAX as u64 / 2;

fn ttl_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(1, MAX_TTL_MS)
}

impl RedisCache {
    /// `SCAN MATCH pattern`, deleting each batch's keys that `keep` accepts.
    async fn scan_delete(
        &self,
        pattern: &str,
        keep: impl Fn(&str) -> bool + Send + Sync,
    ) -> Result<(), CacheError> {
        let mut conn = self.conn.clone();
        let mut cursor: u64 = 0;
        loop {
            let (next, mut keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(pattern)
                .arg("COUNT")
                .arg(512)
                .query_async(&mut conn)
                .await
                .map_err(|e| CacheError::Connection(format!("scan: {e}")))?;
            keys.retain(|k| keep(k));

            if !keys.is_empty() {
                redis::cmd("DEL")
                    .arg(&keys)
                    .query_async::<()>(&mut conn)
                    .await
                    .map_err(|e| CacheError::Connection(format!("del: {e}")))?;
            }

            // Only a zero cursor means the scan is finished. An empty
            // batch does not, and a full one does not mean more.
            if next == 0 {
                return Ok(());
            }
            cursor = next;
        }
    }
}

/// `MATCH` takes a glob, so `*`, `?`, `[`, `]` and `\` are escaped; else a
/// prefix holding one would match outside its namespace.
fn glob_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// A glob matching every key under any of `prefixes`: their common prefix,
/// or their longest common substring when that is longer.
fn shared_pattern(prefixes: &[&str]) -> Option<String> {
    let first = prefixes[0];
    let lcp = prefixes[1..].iter().fold(first, |acc, p| {
        let n = acc
            .char_indices()
            .zip(p.chars())
            .find(|((_, a), b)| a != b)
            .map_or(acc.len().min(p.len()), |((i, _), _)| i);
        &acc[..n]
    });
    let shortest = prefixes
        .iter()
        .min_by_key(|p| p.len())
        .copied()
        .unwrap_or("");
    let mut at: Vec<usize> = shortest.char_indices().map(|(i, _)| i).collect();
    at.push(shortest.len());
    let chars = at.len() - 1;
    // Longest first, so the first hit is the longest.
    let lcs = (1..=chars)
        .rev()
        .find_map(|len| {
            (0..=chars - len)
                .map(|i| &shortest[at[i]..at[i + len]])
                .find(|sub| prefixes.iter().all(|p| p.contains(sub)))
        })
        .unwrap_or("");
    // A short shared part would make Redis send most key names to the client.
    if lcp.len().max(lcs.len()) < MIN_SHARED_PATTERN {
        return None;
    }
    Some(if lcp.len() >= lcs.len() {
        format!("{}*", glob_escape(lcp))
    } else {
        format!("*{}*", glob_escape(lcs))
    })
}

/// Shortest shared part worth one scan for several prefixes (`#org:1:` is 7).
const MIN_SHARED_PATTERN: usize = 8;

#[async_trait]
impl Cache for RedisCache {
    async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
        let mut conn = self.conn.clone();
        conn.get::<_, Option<String>>(key)
            .await
            .map_err(|e| CacheError::Connection(e.to_string()))
    }

    // One `MGET`, not a `GET` per key.
    async fn get_many(&self, keys: &[&str]) -> Result<HashMap<String, String>, CacheError> {
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        let mut conn = self.conn.clone();
        let values: Vec<Option<String>> = redis::cmd("MGET")
            .arg(keys)
            .query_async(&mut conn)
            .await
            .map_err(|e| CacheError::Connection(e.to_string()))?;
        Ok(keys
            .iter()
            .zip(values)
            .filter_map(|(k, v)| Some(((*k).to_owned(), v?)))
            .collect())
    }

    async fn get_bytes(&self, key: &str) -> Result<Option<bytes::Bytes>, CacheError> {
        let mut conn = self.conn.clone();
        conn.get::<_, Option<Vec<u8>>>(key)
            .await
            .map(|v| v.map(Into::into))
            .map_err(|e| CacheError::Connection(e.to_string()))
    }

    async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<(), CacheError> {
        super::check_text(value)?;
        self.set_bytes(key, value.as_bytes(), ttl).await
    }

    /// Raw bytes: Redis strings are binary-safe.
    async fn set_bytes(
        &self,
        key: &str,
        value: &[u8],
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let mut conn = self.conn.clone();
        match self.effective_ttl_ms(ttl) {
            Some(ms) => conn
                .pset_ex::<_, _, ()>(key, value, ms)
                .await
                .map_err(|e| CacheError::Connection(e.to_string())),
            None => conn
                .set::<_, _, ()>(key, value)
                .await
                .map_err(|e| CacheError::Connection(e.to_string())),
        }
    }

    async fn set_forever(&self, key: &str, value: &str) -> Result<(), CacheError> {
        super::check_text(value)?;
        let mut conn = self.conn.clone();
        conn.set::<_, _, ()>(key, value)
            .await
            .map_err(|e| CacheError::Connection(e.to_string()))
    }

    /// Atomic set-if-absent via `SET key value NX [PX ms]`. `NX`
    /// makes the server do the test-and-set in one round trip, which
    /// is what makes `DistributedLock` safe across replicas. Returns
    /// `true` when this call created the key.
    async fn add(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        super::check_text(value)?;
        let mut conn = self.conn.clone();
        let mut cmd = redis::cmd("SET");
        cmd.arg(key).arg(value).arg("NX");
        if let Some(ms) = self.effective_ttl_ms(ttl) {
            cmd.arg("PX").arg(ms);
        }
        // `SET … NX` replies "OK" on success and nil when the key
        // already existed, which decodes as `Some`/`None`.
        let reply: Option<String> = cmd
            .query_async(&mut conn)
            .await
            .map_err(|e| CacheError::Connection(e.to_string()))?;
        Ok(reply.is_some())
    }

    /// `SET … XX` writes only an existing key, in one round trip.
    async fn replace(
        &self,
        key: &str,
        value: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        super::check_text(value)?;
        let mut conn = self.conn.clone();
        let mut cmd = redis::cmd("SET");
        cmd.arg(key).arg(value).arg("XX");
        if let Some(ms) = self.effective_ttl_ms(ttl) {
            cmd.arg("PX").arg(ms);
        }
        let reply: Option<String> = cmd
            .query_async(&mut conn)
            .await
            .map_err(|e| CacheError::Connection(e.to_string()))?;
        Ok(reply.is_some())
    }

    /// `PEXPIRE` / `PERSIST` never create a key, so a racing `delete` stays deleted.
    async fn touch(&self, key: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        let mut conn = self.conn.clone();
        let err = |e: redis::RedisError| CacheError::Connection(e.to_string());
        match self.effective_ttl_ms(ttl) {
            Some(ms) => redis::cmd("PEXPIRE")
                .arg(key)
                .arg(ms)
                .query_async::<bool>(&mut conn)
                .await
                .map_err(err),
            // PERSIST answers 0 for a key without a TTL too, so ask EXISTS.
            None => {
                redis::cmd("PERSIST")
                    .arg(key)
                    .query_async::<()>(&mut conn)
                    .await
                    .map_err(err)?;
                conn.exists::<_, bool>(key).await.map_err(err)
            }
        }
    }

    /// Compare and `DEL` in one script: another client cannot write in between.
    async fn delete_if(&self, key: &str, expected: &str) -> Result<bool, CacheError> {
        super::check_text(expected)?;
        let mut conn = self.conn.clone();
        redis::Script::new(
            r"if redis.call('GET', KEYS[1]) == ARGV[1] then
                return redis.call('DEL', KEYS[1])
              end
              return 0",
        )
        .key(key)
        .arg(expected)
        .invoke_async::<bool>(&mut conn)
        .await
        .map_err(|e| CacheError::Connection(e.to_string()))
    }

    /// Compare and `PEXPIRE` in one script; `0` drops the TTL.
    async fn touch_if(
        &self,
        key: &str,
        expected: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        super::check_text(expected)?;
        let mut conn = self.conn.clone();
        redis::Script::new(
            r"if redis.call('GET', KEYS[1]) ~= ARGV[1] then
                return 0
              end
              if ARGV[2] == '0' then
                redis.call('PERSIST', KEYS[1])
              else
                redis.call('PEXPIRE', KEYS[1], ARGV[2])
              end
              return 1",
        )
        .key(key)
        .arg(expected)
        .arg(self.effective_ttl_ms(ttl).unwrap_or(0))
        .invoke_async::<bool>(&mut conn)
        .await
        .map_err(|e| CacheError::Connection(e.to_string()))
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        let mut conn = self.conn.clone();
        conn.del::<_, ()>(key)
            .await
            .map_err(|e| CacheError::Connection(e.to_string()))
    }

    async fn exists(&self, key: &str) -> Result<bool, CacheError> {
        let mut conn = self.conn.clone();
        conn.exists::<_, bool>(key)
            .await
            .map_err(|e| CacheError::Connection(e.to_string()))
    }

    /// `ASYNC` replies at once; a sync flush of a big DB outlasts the command timeout.
    async fn clear(&self) -> Result<(), CacheError> {
        let mut conn = self.conn.clone();
        redis::cmd("FLUSHDB")
            .arg("ASYNC")
            .query_async::<()>(&mut conn)
            .await
            .map_err(|e| CacheError::Connection(e.to_string()))
    }

    /// `SCAN MATCH <prefix>*` then `DEL`, batch by batch.
    ///
    /// `SCAN` is cursor-based and does not block the server on a large
    /// keyspace, unlike `KEYS`. In exchange it gives no snapshot: a
    /// key created during the sweep may be missed. That is the right
    /// trade for cache invalidation, since a missed key still expires
    /// on its own TTL.
    ///
    /// `MATCH` takes a glob, so `*`, `?`, `[`, `]` and `\` in the
    /// prefix are escaped. Otherwise a prefix holding one of them
    /// would match outside its namespace.
    async fn delete_prefix(&self, prefix: &str) -> Result<(), CacheError> {
        let pattern = format!("{}*", glob_escape(prefix));
        self.scan_delete(&pattern, |_| true).await
    }

    /// One `SCAN` for all of `prefixes`: `MATCH` on the substring they
    /// share, then only keys starting with one of them are deleted.
    /// Prefixes that share too little scan one at a time instead.
    async fn delete_prefixes(&self, prefixes: &[&str]) -> Result<(), CacheError> {
        match prefixes {
            [] => Ok(()),
            [one] => self.delete_prefix(one).await,
            many => match shared_pattern(many) {
                Some(pattern) => {
                    self.scan_delete(&pattern, |k| many.iter().any(|p| k.starts_with(p)))
                        .await
                }
                None => {
                    for p in many {
                        self.delete_prefix(p).await?;
                    }
                    Ok(())
                }
            },
        }
    }

    async fn incr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        self.add_within(key, by, None, ttl)
            .await?
            .ok_or_else(|| CacheError::Connection("incr: no result".to_owned()))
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
}

impl RedisCache {
    /// `INCRBY` by `by`; `None` when that passes `max`.
    async fn add_within(
        &self,
        key: &str,
        by: i64,
        max: Option<i64>,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        // A new counter starts at `by`.
        if max.is_some_and(|max| by > max) {
            return Ok(None);
        }
        let mut conn = self.conn.clone();
        // Increment, and set the TTL only if the key has none, in one
        // atomic server-side step.
        //
        // Setting the TTL only when the key is created is what makes a
        // fixed-window rate limiter work. An EXPIRE on every tick
        // would slide the window forward and the limit would never be
        // reached.
        //
        // Lua rather than `EXPIRE … NX`, which needs Redis 7.0. `EVAL`
        // works from 2.6, so this also runs on ElastiCache and other
        // Redis-compatible servers. After the INCRBY the key always
        // exists, so a `PTTL` below 0 means no expiry is set.
        //
        // The result is read back with `GET`: a Lua number is a double,
        // which rounds counters past 2^53.
        //
        // `INCRBY` reads exactly the `i64` text `counter_value` does; any
        // other value counts as 0, so the counter restarts at `by`.
        //
        // Past `max` it takes the units back; no other client runs in between.
        // That check compares doubles, exact for limits below 2^53.
        let script = redis::Script::new(
            r"local r = redis.pcall('INCRBY', KEYS[1], ARGV[1])
              if type(r) == 'table' and r.err then
                if not string.find(r.err, 'not an integer', 1, true) then
                  return r
                end
                local left = redis.call('PTTL', KEYS[1])
                redis.call('SET', KEYS[1], ARGV[1])
                if left > 0 then
                  redis.call('PEXPIRE', KEYS[1], left)
                end
              elseif ARGV[3] ~= '' and r > tonumber(ARGV[3]) then
                redis.call('DECRBY', KEYS[1], ARGV[1])
                return false
              end
              if tonumber(ARGV[2]) > 0 and redis.call('PTTL', KEYS[1]) < 0 then
                redis.call('PEXPIRE', KEYS[1], ARGV[2])
              end
              return redis.call('GET', KEYS[1])",
        );
        let value: redis::RedisResult<Option<String>> = script
            .key(key)
            .arg(by)
            .arg(self.effective_ttl_ms(ttl).unwrap_or(0))
            .arg(max.map_or_else(String::new, |m| m.to_string()))
            .invoke_async(&mut conn)
            .await;
        let value = match value {
            Ok(value) => value,
            Err(e) if e.to_string().contains("would overflow") => {
                // A sum past i64 is past any `max` too.
                return if max.is_some() {
                    Ok(None)
                } else {
                    Err(super::incr_overflow())
                };
            }
            Err(e) => return Err(CacheError::Connection(e.to_string())),
        };
        value
            .map(|v| {
                v.parse()
                    .map_err(|_| CacheError::Connection(format!("incr: non-integer result {v:?}")))
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic, Arc, Mutex};
    use tokio::net::TcpListener;

    /// A huge TTL must stay a valid `PX`/`PEXPIRE` argument.
    #[test]
    fn ttl_ms_is_clamped_to_a_valid_redis_expire() {
        assert_eq!(ttl_ms(Duration::MAX), MAX_TTL_MS);
        assert!(ttl_ms(Duration::MAX) <= i64::MAX as u64);
        assert_eq!(ttl_ms(Duration::from_millis(1500)), 1500);
        assert_eq!(ttl_ms(Duration::ZERO), 1);
    }

    /// The retry cap and backoff ceiling reach the connection manager.
    #[test]
    fn manager_config_caps_retries_and_backoff() {
        let t = Duration::from_millis(100);
        let config = manager_config(RedisTimeouts::new(t, t));
        assert_eq!(config.number_of_retries(), 2);
        assert_eq!(config.max_delay(), Some(Duration::from_secs(1)));
        assert_eq!(config.connection_timeout(), Some(t));
        assert_eq!(config.response_timeout(), Some(t));
    }

    /// Reads RESP commands and answers them, recording each one.
    async fn ok_server() -> (String, Arc<Mutex<Vec<Vec<String>>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}/", listener.local_addr().unwrap());
        let seen = Arc::<Mutex<Vec<Vec<String>>>>::default();
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut r = BufReader::new(r);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let n: usize = line.trim()[1..].parse().unwrap();
                        let mut cmd = Vec::new();
                        for _ in 0..n {
                            line.clear();
                            r.read_line(&mut line).await.unwrap();
                            let len: usize = line.trim()[1..].parse().unwrap();
                            let mut buf = vec![0; len + 2];
                            r.read_exact(&mut buf).await.unwrap();
                            buf.truncate(len);
                            cmd.push(String::from_utf8(buf).unwrap());
                        }
                        // A finished, empty `SCAN`; all-nil `MGET`; `+OK` for the rest.
                        let reply: Vec<u8> = if cmd[0].eq_ignore_ascii_case("SCAN") {
                            b"*2\r\n$1\r\n0\r\n*0\r\n".to_vec()
                        } else if cmd[0].eq_ignore_ascii_case("MGET") {
                            let mut r = format!("*{}\r\n", cmd.len() - 1).into_bytes();
                            r.extend(b"$-1\r\n".repeat(cmd.len() - 1));
                            r
                        } else {
                            b"+OK\r\n".to_vec()
                        };
                        log.lock().unwrap().push(cmd);
                        w.write_all(&reply).await.unwrap();
                    }
                });
            }
        });
        (url, seen)
    }

    /// `get_many` is one `MGET`, not a `GET` per key.
    #[tokio::test]
    async fn get_many_is_one_mget() {
        let (url, seen) = ok_server().await;
        let cache = RedisCache::new(&url).await.expect("connect");
        let got = cache.get_many(&["a", "b", "c"]).await.expect("get_many");
        assert!(got.is_empty());
        let seen = seen.lock().unwrap();
        assert!(!seen.iter().any(|c| c[0].eq_ignore_ascii_case("GET")));
        let mget: Vec<&Vec<String>> = seen
            .iter()
            .filter(|c| c[0].eq_ignore_ascii_case("MGET"))
            .collect();
        assert_eq!(mget.len(), 1);
        assert_eq!(&mget[0][1..], ["a", "b", "c"]);
    }

    /// `clear` must not wait on a large flush: the command timeout would fail it.
    #[tokio::test]
    async fn clear_flushes_asynchronously() {
        let (url, seen) = ok_server().await;
        let cache = RedisCache::new(&url).await.expect("connect");
        cache.clear().await.expect("clear");
        let seen = seen.lock().unwrap();
        let flush = seen.iter().find(|c| c[0].eq_ignore_ascii_case("FLUSHDB"));
        assert_eq!(flush.map(|c| &c[1..]), Some(&["ASYNC".to_owned()][..]));
    }

    /// `touch` sends `PEXPIRE` / `PERSIST`, never the default's `GET` then `SET`.
    #[tokio::test]
    async fn touch_never_reads_then_writes() {
        let (url, seen) = ok_server().await;
        let cache = RedisCache::new(&url).await.expect("connect");
        let _ = cache.touch("k", Some(Duration::from_secs(60))).await;
        let _ = cache.touch("k", None).await;
        let seen = seen.lock().unwrap();
        let sent = |name: &str| seen.iter().any(|c| c[0].eq_ignore_ascii_case(name));
        assert!(sent("PEXPIRE") && sent("PERSIST"), "{seen:?}");
        assert!(!sent("GET") && !sent("SET"), "{seen:?}");
    }

    /// Many prefixes cost one keyspace scan, matched on what they share.
    #[tokio::test]
    async fn delete_prefixes_scans_once() {
        let (url, seen) = ok_server().await;
        let cache = RedisCache::new(&url).await.expect("connect");
        cache
            .delete_prefixes(&["a:#org:1:x:", "b:#org:1:x:"])
            .await
            .expect("delete");
        let seen = seen.lock().unwrap();
        let scans: Vec<_> = seen
            .iter()
            .filter(|c| c[0].eq_ignore_ascii_case("SCAN"))
            .collect();
        assert_eq!(scans.len(), 1, "{seen:?}");
        assert_eq!(scans[0][3], "*:#org:1:x:*");
    }

    #[test]
    fn shared_pattern_picks_the_longer_match() {
        let p = |v: &[&str]| shared_pattern(v);
        assert_eq!(p(&["abcdefg:x", "abcdefg:y"]).as_deref(), Some("abcdefg:*"));
        assert_eq!(
            p(&["a:#org:1:", "bb:#org:1:"]).as_deref(),
            Some("*:#org:1:*")
        );
        assert_eq!(
            p(&["kk[1]*:ab", "kk[1]*:ac"]).as_deref(),
            Some("kk\\[1\\]\\*:a*")
        );
        assert_eq!(p(&["x", "y"]), None);
        assert_eq!(p(&["ab:x", "ab:y"]), None);
    }

    /// Prefixes sharing too little get one selective scan each, never `MATCH *`.
    #[tokio::test]
    async fn unrelated_prefixes_scan_one_at_a_time() {
        let (url, seen) = ok_server().await;
        let cache = RedisCache::new(&url).await.expect("connect");
        cache.delete_prefixes(&["a:", "b:"]).await.expect("delete");
        let seen = seen.lock().unwrap();
        let patterns: Vec<&str> = seen
            .iter()
            .filter(|c| c[0].eq_ignore_ascii_case("SCAN"))
            .map(|c| c[3].as_str())
            .collect();
        assert_eq!(patterns, ["a:*", "b:*"], "{seen:?}");
    }

    /// A server that accepts but never answers fails the connect, not hangs it.
    #[tokio::test]
    async fn a_silent_server_fails_the_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}/", listener.local_addr().unwrap());
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        let _accept = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                count.fetch_add(1, atomic::Ordering::SeqCst);
                held.push(sock);
            }
        });
        let t = Duration::from_millis(100);
        let start = std::time::Instant::now();
        let built = tokio::time::timeout(
            Duration::from_secs(30),
            RedisCache::with_timeouts(&url, None, RedisTimeouts::new(t, t)),
        )
        .await
        .expect("connect hung past its timeout");
        assert!(built.is_err(), "connected to a silent server");
        // Three 100 ms attempts and two capped waits of 1–2 s (jitter); uncapped, the second is ~100 s.
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "{:?}",
            start.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let attempts = accepted.load(atomic::Ordering::SeqCst);
        assert_eq!(attempts, 3, "one connect and two retries");
    }
}
