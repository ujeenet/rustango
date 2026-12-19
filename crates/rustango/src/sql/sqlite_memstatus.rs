//! SQLite's memory statistics, off by default.
//!
//! With them on, every SQLite allocation and free takes one process-wide
//! mutex; under load every connection's worker thread and every row drop
//! queue on it. An app that opens SQLite itself before rustango does can
//! build SQLite with `LIBSQLITE3_FLAGS=-DSQLITE_DEFAULT_MEMSTATUS=0` instead,
//! which needs no runtime call.

use std::ffi::c_int;
use std::sync::OnceLock;

/// What the first call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemStats {
    /// Turned off.
    Off,
    /// Kept on by the setting.
    On,
    /// SQLite was already initialized (`SQLITE_MISUSE`): left as it was.
    AlreadyStarted,
}

static STATE: OnceLock<MemStats> = OnceLock::new();

/// Apply the setting once: at [`crate::sql::configure_pools`] or at
/// rustango's first SQLite open, whichever comes first.
pub(crate) fn apply_once(keep_stats: bool) -> MemStats {
    *STATE.get_or_init(|| {
        // SAFETY: every rustango SQLite open calls this first and `get_or_init`
        // holds the others, so no rustango thread is inside SQLite. Code that
        // opens SQLite without rustango (a raw sqlx pool) must have done so
        // before this, on a finished init: SQLite then answers `SQLITE_MISUSE`,
        // which leaves the setting alone and never fails the open. Opening
        // such a pool concurrently with rustango's first open is the one case
        // this cannot cover; build with `SQLITE_DEFAULT_MEMSTATUS=0` there.
        unsafe { configure(keep_stats) }
    })
}

/// Set `SQLITE_CONFIG_MEMSTATUS`.
///
/// # Safety
/// No other thread may be initializing SQLite during the call:
/// `sqlite3_config` is not thread-safe. Once SQLite is initialized it returns
/// `SQLITE_MISUSE`, changes nothing, and this reports `AlreadyStarted`.
unsafe fn configure(keep_stats: bool) -> MemStats {
    // SAFETY: the caller guarantees no concurrent SQLite use; the option takes one int.
    let rc = unsafe {
        libsqlite3_sys::sqlite3_config(
            libsqlite3_sys::SQLITE_CONFIG_MEMSTATUS,
            c_int::from(keep_stats),
        )
    };
    match rc {
        libsqlite3_sys::SQLITE_OK if keep_stats => MemStats::On,
        libsqlite3_sys::SQLITE_OK => MemStats::Off,
        rc => {
            tracing::debug!(
                target: "rustango::sql",
                rc,
                "SQLite was initialized before rustango opened it; memory statistics left as they were"
            );
            MemStats::AlreadyStarted
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MemStats, STATE};

    /// Most bytes SQLite counted in use so far: stays 0 while the statistics are off.
    fn memory_highwater() -> i64 {
        // SAFETY: reads a counter; `0` leaves it as it is.
        unsafe { libsqlite3_sys::sqlite3_memory_highwater(0) }
    }

    async fn use_sqlite() {
        let opts = crate::sql::pool::sqlite_connect_options("sqlite::memory:").unwrap();
        let pool = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }

    /// `configure_pools` at boot turns the statistics off before the first connection.
    #[tokio::test]
    async fn boot_turns_memory_statistics_off() {
        // Another test in this process set the tuning first (`cargo test`).
        if !crate::sql::configure_pools(crate::sql::PoolTuning::default()) {
            return;
        }
        use_sqlite().await;
        assert_off();
    }

    /// A pool opened without `configure_pools` gets the default too.
    #[tokio::test]
    async fn a_pool_opened_before_boot_turns_them_off() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master")
            .fetch_one(pool.as_sqlite().unwrap())
            .await
            .unwrap();
        assert_eq!(n, 0);
        assert_off();
    }

    fn assert_off() {
        match STATE.get() {
            Some(MemStats::AlreadyStarted) => {}
            state => {
                assert_eq!(state, Some(&MemStats::Off), "the setting was not applied");
                assert_eq!(memory_highwater(), 0, "SQLite still counts its memory");
            }
        }
    }
}
