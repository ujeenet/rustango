//! SQLite's memory statistics, off by default.
//!
//! With them on, every SQLite allocation and free takes one process-wide
//! mutex; under load every connection's worker thread and every row drop
//! queue on it.

use std::ffi::c_int;
use std::sync::OnceLock;

/// What the one `sqlite3_config` call did.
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

/// Apply the setting once, before the first connection opens.
pub(crate) fn configure(keep_stats: bool) -> MemStats {
    *STATE.get_or_init(|| {
        let on = c_int::from(keep_stats);
        // SAFETY: `SQLITE_CONFIG_MEMSTATUS` takes one int. SQLite allows the call
        // only before `sqlite3_initialize`; later it returns SQLITE_MISUSE and
        // changes nothing. `OnceLock` makes this the only call from rustango.
        let rc =
            unsafe { libsqlite3_sys::sqlite3_config(libsqlite3_sys::SQLITE_CONFIG_MEMSTATUS, on) };
        match rc {
            libsqlite3_sys::SQLITE_OK if keep_stats => MemStats::On,
            libsqlite3_sys::SQLITE_OK => MemStats::Off,
            rc => {
                tracing::debug!(
                    target: "rustango::sql",
                    rc,
                    "SQLite was initialized before rustango's first pool; memory statistics left as they were"
                );
                MemStats::AlreadyStarted
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{configure, MemStats};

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

    /// Building the options turns the statistics off before the first connection.
    #[tokio::test]
    async fn the_first_pool_turns_memory_statistics_off() {
        use_sqlite().await;
        match configure(true) {
            // Another test in this process opened SQLite first (`cargo test`).
            MemStats::AlreadyStarted => {}
            state => {
                assert_eq!(state, MemStats::Off, "the default is off");
                assert_eq!(memory_highwater(), 0, "SQLite still counts its memory");
            }
        }
    }
}
