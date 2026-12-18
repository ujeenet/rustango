//! SQLite's double-quoted string literals, off on every connection.
//!
//! By default SQLite reads `"col"` that names no column as the string
//! `'col'`, so a query naming a dropped column returns its name as the value.
//! With this off it fails with `no such column`. Registered as an
//! auto-extension: SQLite runs it inside every open that follows, in this
//! process, for every pool, side connection and lock file alike.

use std::ffi::{c_char, c_int};
use std::sync::Once;

/// Turn the literals off on each SQLite connection opened from now on.
pub(crate) fn forbid_on_new_connections() {
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| {
        // SAFETY: `sqlite3_auto_extension` takes a lock of its own and keeps the
        // pointer; `forbid` is a plain `extern "C"` fn that lives for the process.
        let rc = unsafe { libsqlite3_sys::sqlite3_auto_extension(Some(forbid)) };
        if rc != libsqlite3_sys::SQLITE_OK {
            tracing::warn!(target: "rustango::sql", rc, "SQLite double-quoted strings left on");
        }
    });
}

/// SQLite calls this on each new connection, before anyone else uses it.
///
/// # Safety
/// `db` is the open handle SQLite passes in.
unsafe extern "C" fn forbid(
    db: *mut libsqlite3_sys::sqlite3,
    _err: *mut *mut c_char,
    _api: *const libsqlite3_sys::sqlite3_api_routines,
) -> c_int {
    for op in [
        libsqlite3_sys::SQLITE_DBCONFIG_DQS_DML,
        libsqlite3_sys::SQLITE_DBCONFIG_DQS_DDL,
    ] {
        // SAFETY: `db` is valid for the call; both options take an int and an
        // optional `int*` for the old value, passed as null.
        let rc = unsafe {
            libsqlite3_sys::sqlite3_db_config(db, op, 0 as c_int, std::ptr::null_mut::<c_int>())
        };
        if rc != libsqlite3_sys::SQLITE_OK {
            return rc;
        }
    }
    libsqlite3_sys::SQLITE_OK
}
