//! Random passwords and keys for tests, so none is written in the source.
//!
//! A secret belongs to a label: the same label gives the same secret for
//! as long as the test process runs, and another label gives another one.
//!
//! ```
//! use rustango::testkit::secrets;
//!
//! let password = secrets::password("alice");
//! assert_eq!(password, secrets::password("alice"));
//! assert_ne!(password, secrets::password("a wrong one"));
//! assert_eq!(secrets::key("sessions").len(), 32);
//! ```

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

/// The value kept for `label`, made on first use.
fn kept<T: Clone>(all: &Mutex<HashMap<String, T>>, label: &str, make: fn() -> T) -> T {
    all.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(label.to_owned())
        .or_insert_with(make)
        .clone()
}

/// 32 random bytes for `label`: a session, signing or encryption key.
#[must_use]
pub fn key(label: &str) -> [u8; 32] {
    static KEYS: LazyLock<Mutex<HashMap<String, [u8; 32]>>> = LazyLock::new(Mutex::default);
    kept(&KEYS, label, rand::random)
}

/// A password for `label` that passes the default password rules: 24
/// letters and digits, with both cases and a digit.
#[must_use]
pub fn password(label: &str) -> String {
    static PASSWORDS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
    kept(&PASSWORDS, label, || loop {
        use rand::Rng as _;
        let password: String = rand::rngs::OsRng
            .sample_iter(rand::distributions::Alphanumeric)
            .take(24)
            .map(char::from)
            .collect();
        let has = |class: fn(&u8) -> bool| password.bytes().any(|b| class(&b));
        if has(u8::is_ascii_uppercase) && has(u8::is_ascii_lowercase) && has(u8::is_ascii_digit) {
            return password;
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_label_keeps_its_secret_and_shares_it_with_no_other() {
        let password = super::password("a");
        assert_eq!(password, super::password("a"));
        assert_ne!(password, super::password("b"));
        assert_eq!(password.len(), 24);
        assert_ne!(super::key("a"), super::key("b"));
    }
}
