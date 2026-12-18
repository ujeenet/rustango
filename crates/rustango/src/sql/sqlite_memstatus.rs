//! SQLite's memory statistics, off by default.
//!
//! With them on, every SQLite allocation and free takes one process-wide
//! mutex; under load every connection's worker thread and every row drop
//! queue on it. An app that opens SQLite itself before rustango's boot can
//! build SQLite with `LIBSQLITE3_FLAGS=-DSQLITE_DEFAULT_MEMSTATUS=0` instead,
//! which needs no runtime call.

use std::ffi::c_int;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// What the boot call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemStats {
    /// Turned off.
    Off,
    /// Kept on by the setting.
    On,
    /// rustango had opened SQLite already: not touched.
    Skipped,
    /// SQLite was already initialized (`SQLITE_MISUSE`): left as it was.
    AlreadyStarted,
}

static STATE: OnceLock<MemStats> = OnceLock::new();

/// Set once rustango builds SQLite options: from then on a connection may be open.
static SQLITE_USED: AtomicBool = AtomicBool::new(false);

/// Note that rustango is about to open SQLite.
pub(crate) fn note_sqlite_used() {
    SQLITE_USED.store(true, Ordering::Release);
}

/// Apply the setting once, at boot ([`crate::sql::configure_pools`]).
pub(crate) fn configure_at_boot(keep_stats: bool) -> MemStats {
    *STATE.get_or_init(|| {
        if SQLITE_USED.load(Ordering::Acquire) {
            tracing::debug!(
                target: "rustango::sql",
                "a SQLite pool was opened before configure_pools; memory statistics left on"
            );
            return MemStats::Skipped;
        }
        // SAFETY: configure_pools runs at boot, before the app uses SQLite (its
        // documented contract), and rustango has opened no SQLite connection yet
        // (checked above), so no other thread is inside SQLite.
        unsafe { configure(keep_stats) }
    })
}

/// Set `SQLITE_CONFIG_MEMSTATUS`.
///
/// # Safety
/// No other thread may be using SQLite during the call: `sqlite3_config` is
/// not thread-safe. Once SQLite is initialized it returns `SQLITE_MISUSE`
/// and changes nothing.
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
                "SQLite was initialized before configure_pools; memory statistics left as they were"
            );
            MemStats::AlreadyStarted
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{configure_at_boot, MemStats, STATE};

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
        match STATE.get() {
            Some(MemStats::AlreadyStarted) => {}
            state => {
                assert_eq!(
                    state,
                    Some(&MemStats::Off),
                    "configure_pools did not set it"
                );
                assert_eq!(memory_highwater(), 0, "SQLite still counts its memory");
            }
        }
    }

    /// A pool opened before boot config: the call is skipped, never raced.
    #[tokio::test]
    async fn a_pool_opened_before_boot_skips_the_call() {
        use_sqlite().await;
        if crate::sql::configure_pools(crate::sql::PoolTuning::default()) {
            assert_eq!(configure_at_boot(false), MemStats::Skipped);
        }
    }
}
