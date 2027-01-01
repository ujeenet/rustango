//! The process's working directory, for lib tests that change or read it.

use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

static LOCK: Mutex<()> = Mutex::new(());

/// While it lives no other test moves the directory; the drop puts it back,
/// also after a panic.
pub(crate) struct Cwd {
    before: PathBuf,
    _lock: MutexGuard<'static, ()>,
}

impl Cwd {
    /// Keep the directory as it is, for a test that reads it.
    pub(crate) fn hold() -> Self {
        let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        Self {
            before: env::current_dir().expect("a working directory"),
            _lock: lock,
        }
    }

    /// Move to `dir`. Make `dir` first: it must outlive this.
    pub(crate) fn change(dir: &Path) -> Self {
        let held = Self::hold();
        env::set_current_dir(dir).expect("change the working directory");
        held
    }
}

impl Drop for Cwd {
    fn drop(&mut self) {
        // The lock goes after this body.
        let _ = env::set_current_dir(&self.before);
    }
}

/// A test that fails in its directory leaves neither it nor the lock behind.
#[test]
fn a_panic_puts_the_directory_back() {
    let before = {
        let _cwd = Cwd::hold();
        env::current_dir().unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let failed = std::panic::catch_unwind(|| {
        let _cwd = Cwd::change(dir.path());
        panic!("a failed test");
    });
    assert!(failed.is_err());
    let _cwd = Cwd::hold();
    assert_eq!(env::current_dir().unwrap(), before);
}
