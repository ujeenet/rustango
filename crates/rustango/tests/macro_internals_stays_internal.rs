//! Nothing outside the derive macro imports `sql::__macro_internals`
//! (#1431).
//!
//! The module carries "**Not part of the public API; do not import**"
//! and had fourteen call sites across twelve files: nine in-tree
//! tests, four in the `cookbook_blog` example (two in its request
//! handlers, two in its chapter-3 test) and one in **rustango's own
//! library**, `tenancy::permissions`. A reader copying that pattern
//! copied an import the crate forbids, against a function `cargo doc`
//! will not show them because the module is `#[doc(hidden)]`.
//!
//! (The breakdown used to read "ten in-tree tests, the cookbook's
//! chapter-3 test, and two in the flagship example" — which sums to
//! thirteen, counts `cookbook_blog` twice under two names, and omits
//! the library's own call site, the one that most undermines the
//! prohibition. That site is gone and the guard walks `src/` too, #1516.)
//!
//! They were not misusing it. There was no public way to run an
//! aggregate or a prefetch against a specific executor rather than a
//! pool, and four of the twelve re-exports — `fetch_aggregate_on`,
//! `select_rows_on`, `annotate_count_children{,_on}` — were never
//! emitted by the macro at all. They had been filed as codegen support
//! and were never that.
//!
//! Those are public now, so the prohibition is one a caller can actually
//! keep. This guard is what makes it stay true: a prohibition the
//! framework's own example violates is not a prohibition, and prose
//! alone did not stop it the first time.

use std::fs;
use std::path::Path;

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

#[test]
fn nothing_outside_the_macro_imports_macro_internals() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&crate_root.join("src"), &mut files);
    rust_files(&crate_root.join("tests"), &mut files);
    rust_files(&crate_root.join("examples"), &mut files);

    let mut offenders = Vec::new();
    for path in files {
        // `sql/mod.rs` defines the module. This file names it to forbid it;
        // so does the test on why the `postgres` gate leaked into the derive.
        let rel = path.strip_prefix(crate_root).unwrap_or(&path);
        if [
            "src/sql/mod.rs",
            "tests/macro_internals_stays_internal.rs",
            "tests/soft_delete_without_postgres.rs",
        ]
        .iter()
        .any(|allowed| rel == Path::new(allowed))
        {
            continue;
        }
        let Ok(src) = fs::read_to_string(&path) else {
            continue;
        };
        if src.contains("__macro_internals") {
            offenders.push(
                path.strip_prefix(crate_root)
                    .unwrap_or(&path)
                    .display()
                    .to_string(),
            );
        }
    }

    offenders.sort();
    assert!(
        offenders.is_empty(),
        "{} file(s) import `sql::__macro_internals`, which is `#[doc(hidden)]` and \
         documented as \"do not import\" (#1431). The executor-taking operations are \
         public — use `rustango::sql::{{fetch_aggregate_on, insert_on, update_on, \
         bulk_insert_on, annotate_count_children_on}}`. `delete_on` and \
         `insert_returning_on` are deliberately still hidden — nothing outside \
         codegen had asked for them. If you need one of those, that is a missing \
         public API and belongs on #1431, not an import from here.\n  {}",
        offenders.len(),
        offenders.join("\n  ")
    );
}

/// Macro output reaches the crate only through the hidden `__rt` module,
/// so the public tree can move without breaking derives.
#[test]
fn macros_emit_only_root_rt_paths() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../rustango-macros/src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(
        !files.is_empty(),
        "no macro sources under {}",
        src.display()
    );
    let mut offenders = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        // A root bound to another name would slip past the scan below.
        for (n, line) in text.lines().enumerate() {
            if let Some((lhs, _)) = line.split_once("rustango_root()") {
                if let Some(bound) = lhs.trim().strip_prefix("let ") {
                    if !bound.trim_end_matches([' ', '=']).starts_with("root") {
                        offenders.push(format!("{name}:{}: root bound as `{bound}`", n + 1));
                    }
                }
            }
        }
        // Comments (and emitted doc text) are prose, not paths.
        for (n, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            let mut rest = line;
            while let Some(i) = rest.find("#root") {
                let tail = &rest[i + "#root".len()..];
                let ident_end = tail
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(tail.len());
                let after = &tail[ident_end..];
                if after.starts_with("::") && !after.starts_with("::__rt::") {
                    offenders.push(format!("{name}:{}: {}", n + 1, line.trim()));
                }
                rest = tail;
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "macro code must emit `#root::__rt::…`, not other `#root::` paths:\n  {}",
        offenders.join("\n  ")
    );
}

/// `__rt` is the only hidden module for macros at the crate root, and nothing
/// outside the macros names it. `__dynmodels` is the private door of the crate
/// `rustango-dynmodels`.
#[test]
fn nothing_outside_the_macros_names_rt() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib = fs::read_to_string(crate_root.join("src/lib.rs")).unwrap();
    let stray: Vec<&str> = lib
        .lines()
        .filter(|l| {
            (l.starts_with("pub mod __")
                && !l.starts_with("pub mod __rt ")
                && *l != "pub mod __dynmodels;")
                || (l.starts_with("pub use ") && l.contains(" as __"))
        })
        .collect();
    assert!(
        stray.is_empty(),
        "hidden macro support goes in `__rt`, not at the root: {stray:?}"
    );

    let mut files = Vec::new();
    rust_files(&crate_root.join("src"), &mut files);
    rust_files(&crate_root.join("tests"), &mut files);
    rust_files(&crate_root.join("examples"), &mut files);
    let mut offenders = Vec::new();
    for path in files {
        let rel = path.strip_prefix(crate_root).unwrap_or(&path);
        // lib.rs defines it; sql/macros.rs holds the macros it re-exports;
        // this file names it; the dotenv test drives the
        // `#[rustango::main]` helper directly.
        if [
            "src/lib.rs",
            "src/sql/macros.rs",
            "tests/macro_internals_stays_internal.rs",
            "tests/main_macro_loads_dotenv.rs",
        ]
        .iter()
        .any(|allowed| rel == Path::new(allowed))
        {
            continue;
        }
        let Ok(src) = fs::read_to_string(&path) else {
            continue;
        };
        if src.contains("__rt::") {
            offenders.push(rel.display().to_string());
        }
    }
    offenders.sort();
    assert!(
        offenders.is_empty(),
        "`rustango::__rt` is the macros' private path; use the public module instead:\n  {}",
        offenders.join("\n  ")
    );
}
