//! Slice 17.1 invariant: `#[derive(Model)]` (and friends) must not
//! emit backend `#[cfg(feature = ...)]` arms into consumer-crate code,
//! where they test the *consumer's* features, not rustango's.
//!
//! The PG-typed `LoadRelated`, `save` / `save_on`, reverse-FK and
//! aliased-row helpers still carry `cfg(feature = "postgres")`; moving
//! them behind rustango-side aliases changes generated code, so it waits
//! for a minor release. Until then this is a ratchet: no MySQL or SQLite
//! arm at all, and no new Postgres one.
//!
//! Grep, not expansion: a consumer-side check needs a fixture crate
//! built without rustango's default features.

use std::path::{Path, PathBuf};

/// `cfg(feature = "postgres")` occurrences left in the macro source.
/// Lower it when one goes; never raise it.
const POSTGRES_ARMS_LEFT: usize = 0;

/// Every `.rs` file under the macro crate's `src/`, concatenated.
fn macro_source() -> String {
    fn walk(dir: &Path, out: &mut String) {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|x| x == "rs") {
                out.push_str(&std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("rustango-macros/src");
    let mut body = String::new();
    walk(&src, &mut body);
    body
}

#[test]
fn macro_emits_no_mysql_or_sqlite_cfg_arms() {
    let body = macro_source();
    for needle in [r#"cfg(feature = "mysql")"#, r#"cfg(feature = "sqlite")"#] {
        assert!(
            !body.contains(needle),
            "rustango-macros/src contains `{needle}`: backend cfgs must not be \
             emitted into consumer code. Gate inside rustango and call it unconditionally."
        );
    }
}

#[test]
fn macro_emits_no_new_postgres_cfg_arms() {
    let n = macro_source()
        .matches(r#"cfg(feature = "postgres")"#)
        .count();
    assert_eq!(
        n, POSTGRES_ARMS_LEFT,
        "`cfg(feature = \"postgres\")` count in rustango-macros/src changed: gate new \
         backend code inside rustango, and lower POSTGRES_ARMS_LEFT when one goes."
    );
}
