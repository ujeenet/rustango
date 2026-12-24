//! Production code reads the database URL through one resolver.
//!
//! A raw `std::env::var("DATABASE_URL")` ignores `DB_HOST`, `DB_USER`
//! and the rest, so `manage`, `migrate` and the server each refused a
//! deployment configured with the separate vars. Test modules are exempt:
//! they read a test database's URL, not the app's configuration. The tests
//! of the examples are not.

use std::path::{Path, PathBuf};

/// Raw reads that bypass `env::database_url_from_env`: any call with only
/// the name, such as `var("DATABASE_URL")` or `required::<String>(..)`.
const RAW: &[&str] = &[
    "(\"DATABASE_URL\")",
    "(\"DB_HOST\")",
    "(\"DB_USER\")",
    "(\"DB_PASSWORD\")",
    "(\"DB_NAME\")",
];

/// The other places with app or framework code, from this crate's root.
const OTHER_ROOTS: &[&str] = &[
    "../cargo-rustango/src",
    "../rustango-dynmodels/src",
    "../rustango-schedules/src",
    "../rustango-schedules/examples",
    "../rustango-telemetry/src",
    "examples",
    "../../examples",
];

/// Files allowed a raw read, with the reason.
const ALLOWED: &[(&str, &str)] = &[
    ("src/env.rs", "the resolver itself"),
    (
        "src/testkit/matrix.rs",
        "the test matrix's Postgres URL, next to MYSQL_TEST_URL; not app config",
    ),
];

/// Calls that only look like a raw read, with the reason: file, call.
const NOT_A_READ: &[(&str, &str, &str)] = &[
    (
        "examples/cookbook_blog/tests/cookbook_chapter01_manage.rs",
        ".env_remove(\"DATABASE_URL\")",
        "takes the variable away from a child process",
    ),
    (
        "examples/cookbook_blog/tests/cookbook_chapter21_secrets.rs",
        "secrets.get(\"DB_PASSWORD\")",
        "the store adds its prefix: it reads COOKBOOK21_DB_PASSWORD",
    ),
    (
        "../../examples/warehouse_console/src/commands.rs",
        "var(\"DB_HOST\")",
        "one part of the server that new tenant databases go on; a URL is one string",
    ),
    (
        "../../examples/warehouse_console/src/commands.rs",
        "var(\"DB_USER\")",
        "one part of the server that new tenant databases go on; a URL is one string",
    ),
    (
        "../../examples/warehouse_console/src/commands.rs",
        "var(\"DB_PASSWORD\")",
        "one part of the server that new tenant databases go on; a URL is one string",
    ),
];

/// `line` of `file` without the calls [`NOT_A_READ`] lists for it.
fn without_known_calls(file: &str, line: &str) -> String {
    NOT_A_READ
        .iter()
        .filter(|(f, _, _)| *f == file)
        .fold(line.to_owned(), |l, (_, call, _)| l.replace(call, ""))
}

fn crate_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// `tests` is for the examples: people copy their tests, and those read the
/// app's own database. This crate's tests read a test database's URL.
fn source_files(dir: &Path, tests: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            let skip = matches!(name.as_str(), "target" | "node_modules");
            if !skip && (tests || name != "tests") {
                source_files(&path, tests, out);
            }
        } else if name.ends_with(".rs") && (tests || !name.ends_with("tests.rs")) {
            out.push(path);
        }
    }
}

/// `test` as a whole token inside a `#[cfg(...)]`.
fn is_test_gate(attr: &str) -> bool {
    let b = attr.as_bytes();
    let mut from = 0;
    while let Some(hit) = attr[from..].find("test") {
        let s = from + hit;
        let e = s + 4;
        let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        if (s == 0 || !ident(b[s - 1])) && (e >= b.len() || !ident(b[e])) {
            return true;
        }
        from = e;
    }
    false
}

/// Source with every test-gated item removed (brace counting; rustfmt'd input).
fn without_test_modules(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut rest = src;
    while let Some(at) = rest.find("#[cfg(") {
        let attr_end = rest[at..].find(")]").map_or(rest.len(), |e| at + e + 2);
        if !is_test_gate(&rest[at..attr_end]) {
            out.push_str(&rest[..attr_end]);
            rest = &rest[attr_end..];
            continue;
        }
        out.push_str(&rest[..at]);
        let after = &rest[at..];
        let Some(open) = after.find('{') else {
            break;
        };
        let mut depth = 0i32;
        let mut end = None;
        for (i, ch) in after[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(open + i + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        match end {
            Some(e) => rest = &after[e..],
            None => break,
        }
    }
    out.push_str(rest);
    out
}

#[test]
fn production_code_resolves_the_database_url_in_one_place() {
    let root = crate_root();
    let mut files = Vec::new();
    source_files(&root.join("src"), false, &mut files);
    assert!(!files.is_empty(), "found no source files to scan");
    for other in OTHER_ROOTS {
        let before = files.len();
        source_files(&root.join(other), other.ends_with("examples"), &mut files);
        assert!(files.len() > before, "no source files in `{other}`");
    }

    let mut problems = Vec::new();
    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if ALLOWED.iter().any(|(f, _)| *f == rel) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for (idx, line) in without_test_modules(&text).lines().enumerate() {
            let t = line.trim_start();
            if t.starts_with("//") || t.starts_with('*') {
                continue;
            }
            let checked = without_known_calls(&rel, line);
            if RAW.iter().any(|raw| checked.contains(raw)) {
                problems.push(format!("{rel}:{}: {}", idx + 1, line.trim()));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "raw DATABASE_URL read(s) skip the DB_* vars:\n  {}\n\nUse \
         `crate::env::database_url_from_env()`. If a site genuinely cannot, \
         add it to ALLOWED with the reason.",
        problems.join("\n  "),
    );
}

#[test]
fn every_allowed_path_still_exists() {
    let root = crate_root();
    for (rel, _why) in ALLOWED {
        assert!(root.join(rel).is_file(), "ALLOWED names missing `{rel}`");
    }
    for (rel, call, _why) in NOT_A_READ {
        let text = std::fs::read_to_string(root.join(rel)).unwrap_or_default();
        assert!(text.contains(call), "`{rel}` has no `{call}` any more");
    }
}

/// A listed call hides only itself, and only in its own file.
#[test]
fn a_known_call_does_not_hide_a_read_beside_it() {
    let (file, call, _) = NOT_A_READ[0];
    let read = "std::env::var(\"DATABASE_URL\")";
    let line = format!("{call}; {read}");
    assert!(without_known_calls(file, &line).contains(read));
    assert_eq!(without_known_calls("src/other.rs", call), call);
}

#[test]
fn a_test_module_is_not_scanned() {
    let src =
        "fn a() {}\n#[cfg(test)]\nmod tests {\n  std::env::var(\"DATABASE_URL\");\n}\nfn b() {}";
    let out = without_test_modules(src);
    assert!(
        !out.contains("DATABASE_URL") && out.contains("fn b()"),
        "{out}"
    );
}
