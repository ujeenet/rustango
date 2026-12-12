//! Backing test for `docs/testing.md` — the assertion-helper inventory.
//!
//! Some doc pages publish a *list the code owns*: "also available:
//! …", a table of features, a set of context keys. Those read as
//! complete, and a reader treats them as complete — so the failure
//! when one falls behind is not that the page is wrong, it is that a
//! helper exists and nobody can find it.
//!
//! This file is for that class. One assertion per published list,
//! rather than a new test file per sentence.
//!
//! Nothing here is wrong today. It is here so that stays true.

// No feature gate, deliberately. This reads files off disk and calls
// nothing from the crate, so gating it only decides whether it runs —
// and it was `#![cfg(feature = "sqlite")]`, which is not in the default
// feature set, so `cargo test -p rustango --test docs_inventories`
// reported `ok. 0 passed` while proving nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Pages carrying the inventory — the English one and its translations.
const TESTING_PAGES: &[&str] = &[
    "docs/testing.md",
    "docs/de/testing.md",
    "docs/es/testing.md",
    "docs/fr/testing.md",
];

/// std macros that appear in the pages' Rust samples. They are not
/// helpers and never were.
///
/// The `assert_` prefix does the rest of the work: it keeps out
/// camelCase `assertFoo` helper names a page may quote from elsewhere,
/// and the English words "assertion" and "assertions".
const STD_MACROS: &[&str] = &["assert_eq", "assert_ne"];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("resolve repo root")
}

/// Every helper `rustango::testkit::assertions` exports.
fn exported_helpers(root: &Path) -> BTreeSet<String> {
    let src = root.join("crates/rustango/src/testkit/assertions.rs");
    let text = std::fs::read_to_string(src).expect("read testkit/assertions.rs");

    let mut names: BTreeSet<String> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("pub fn "))
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<String>()
        })
        .filter(|n| n.starts_with("assert_"))
        .collect();
    // Re-exports count too: `pub use query_counter::{assert_num_queries, ..};`.
    for line in text.lines().filter(|l| l.trim().starts_with("pub use ")) {
        names.extend(
            line.split(|c: char| !is_ident(c))
                .filter(|w| w.starts_with("assert_"))
                .map(str::to_string),
        );
    }

    assert!(
        !names.is_empty(),
        "parsed no `pub fn assert_*` out of testkit/assertions.rs — the module \
         moved or changed shape, so this guard is no longer reading what it \
         claims to"
    );
    names
}

/// Helper names a page mentions.
///
/// Every `assert_*` token on the page, minus the std macros. Scoping by
/// token rather than by section heading is what lets one rule read all
/// four translations: the helper names are the same identifiers in
/// every language while the headings around them are not.
fn mentioned_helpers(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0;

    while i < bytes.len() {
        if !bytes[i].is_ascii_alphabetic() || (i > 0 && is_ident(bytes[i - 1])) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_ident(bytes[i]) {
            i += 1;
        }
        let word: String = bytes[start..i].iter().collect();
        if word.starts_with("assert_") && !STD_MACROS.contains(&word.as_str()) {
            out.insert(word);
        }
    }
    out
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

#[test]
fn the_documented_assertion_helpers_are_the_ones_that_exist() {
    let root = repo_root();
    let exported = exported_helpers(&root);

    for page in TESTING_PAGES {
        let text = std::fs::read_to_string(root.join(page)).expect("read page");
        let mentioned = mentioned_helpers(&text);

        let missing: Vec<&String> = exported.difference(&mentioned).collect();
        let invented: Vec<&String> = mentioned.difference(&exported).collect();

        assert!(
            missing.is_empty() && invented.is_empty(),
            "{page} does not list the helpers `testkit::assertions` exports.\n  \
             exported but undocumented: {missing:?}\n  \
             documented but nonexistent: {invented:?}\n\n\
             The page presents this as the available set, so a helper missing \
             from it exists and cannot be found, and one only the page has \
             does not compile."
        );
    }
}

// =====================================================================
// `docs/logging.md` — the tracing-target table
// =====================================================================

/// Pages carrying the target table.
const LOGGING_PAGES: &[&str] = &[
    "docs/logging.md",
    "docs/de/logging.md",
    "docs/es/logging.md",
    "docs/fr/logging.md",
];

/// Modules whose tracing targets keep the module's old path (`new` -> `old`).
const NESTED_MOVES: &[(&str, &str)] = &[
    ("manage::migrate", "migrate::manage"),
    ("manage::cli", "manage"),
    ("testkit::client", "test_client"),
    ("testkit::server", "test_server"),
    ("testkit::assertions", "test_assertions"),
    ("testkit::filter", "test_filter"),
    ("testkit::data", "test_data"),
    ("testkit::factory", "test_factory"),
    ("testkit::settings", "test_settings"),
    ("testkit::db", "test_db"),
    ("http::error_pages", "errors"),
    ("http::methods", "http_methods"),
    ("http::query_string", "http_query"),
    ("templates::views", "template_views"),
    ("templates::debug", "template_debug"),
    (
        "templates::context_processors",
        "template_context_processors",
    ),
    ("templates::extensions", "template_extensions"),
    ("auth::decorators", "auth_decorators"),
    ("auth::flows", "auth_flows"),
    ("auth::signed_cookie", "session"),
    ("auth::session_store", "sessions"),
    ("cache::fragment", "cache_fragment"),
    ("cache::page", "cache_page"),
    ("email::jobs", "email_jobs"),
    ("email::templates", "email_templates"),
];

/// Groups a module moved into in 0.80.0; its target is the path without the group.
const MOVED_INTO: &[&str] = &[
    "testkit",
    "text",
    "crypto",
    "middleware",
    "http",
    "templates",
    "api",
    "orm",
    "auth",
    "query",
    "core",
    "cache",
    "email",
    "jobs",
    "storage",
    "server",
];

/// Every `target: "rustango::…"` in the source: `(all, named)`, where
/// `named` leaves out targets that only pin their module path (`all`
/// still holds them, so a documented module-path target is real). A
/// module moved into a group keeps its old path as its target.
fn explicit_targets(root: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let src = root.join("crates/rustango/src");
    let mut all = BTreeSet::new();
    let mut named = BTreeSet::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let module = module_path_of(&src, &path);
                let old = NESTED_MOVES
                    .iter()
                    .find_map(|(new, old)| {
                        let rest = module.strip_prefix(&format!("rustango::{new}"))?;
                        (rest.is_empty() || rest.starts_with("::"))
                            .then(|| format!("rustango::{old}{rest}"))
                    })
                    .or_else(|| {
                        let rest = module.strip_prefix("rustango::")?;
                        let (group, tail) = rest.split_once("::")?;
                        MOVED_INTO
                            .contains(&group)
                            .then(|| format!("rustango::{tail}"))
                    });
                let pinned_to = |t: &str, module: &str| {
                    t == module
                        || t.strip_prefix(&format!("{module}::")).is_some_and(|m| {
                            text.lines().any(|l| {
                                l.trim_start()
                                    .trim_start_matches("pub ")
                                    .starts_with(&format!("mod {m} {{"))
                            })
                        })
                };
                let pinned = |t: &str| {
                    pinned_to(t, &module) || old.as_deref().is_some_and(|o| pinned_to(t, o))
                };
                for line in text.lines() {
                    let mut rest = line;
                    while let Some(at) = rest.find("target: \"rustango::") {
                        let tail = &rest[at + "target: \"".len()..];
                        if let Some(end) = tail.find('"') {
                            let t = tail[..end].to_owned();
                            if !pinned(&t) {
                                named.insert(t.clone());
                            }
                            all.insert(t);
                            rest = &tail[end..];
                        } else {
                            break;
                        }
                    }
                }
            }
        }
    }
    assert!(
        !named.is_empty(),
        "found no `target: \"rustango::…\"` sites — the convention changed, \
         so this guard is no longer reading what it claims to"
    );
    (all, named)
}

/// `src/a/b.rs` and `src/a/b/mod.rs` → `rustango::a::b`.
fn module_path_of(src: &Path, file: &Path) -> String {
    let rel = file
        .strip_prefix(src)
        .expect("under src")
        .with_extension("");
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if matches!(parts.last().map(String::as_str), Some("mod" | "lib")) {
        parts.pop();
    }
    std::iter::once("rustango".to_owned())
        .chain(parts)
        .collect::<Vec<_>>()
        .join("::")
}

/// Targets a page's table lists, as `| `rustango::x` | …` rows.
fn documented_targets(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("| `rustango::"))
        .filter_map(|rest| rest.split('`').next())
        .map(|name| format!("rustango::{name}"))
        .collect()
}

/// The page presents the table as *the* filter vocabulary: a reader picks
/// `RUST_LOG=rustango::tenancy=debug` off it. A target missing from the
/// table is a subsystem nobody can turn up, and one only the table has is
/// a filter that matches nothing and looks like silence.
#[test]
fn the_documented_tracing_targets_are_the_ones_that_exist() {
    let root = repo_root();
    let (actual, named) = explicit_targets(&root);

    for page in LOGGING_PAGES {
        let path = root.join(page);
        if !path.exists() {
            continue; // translation not landed yet
        }
        let text = std::fs::read_to_string(&path).expect("read page");
        let documented = documented_targets(&text);

        let missing: Vec<&String> = named.difference(&documented).collect();
        let invented: Vec<&String> = documented.difference(&actual).collect();

        assert!(
            missing.is_empty() && invented.is_empty(),
            "{page}'s target table does not match the code.\n  \
             emitted but undocumented: {missing:?}\n  \
             documented but never emitted: {invented:?}"
        );
    }
}

// =====================================================================
// Branding: the `[admin]` / `[brand]` key tables and the console's env vars
// =====================================================================
//
// English only: the translations do not carry these sections yet.

/// `pub` field names of `pub struct <name>` in `config/sections.rs`.
fn settings_fields(root: &Path, name: &str) -> BTreeSet<String> {
    let text = std::fs::read_to_string(root.join("crates/rustango/src/config/sections.rs"))
        .expect("read config/sections.rs");
    let open = format!("pub struct {name} {{");
    let fields: BTreeSet<String> = text
        .lines()
        .skip_while(|l| l.trim() != open)
        .skip(1)
        .take_while(|l| l.trim() != "}")
        .filter_map(|l| l.trim().strip_prefix("pub "))
        .filter_map(|rest| rest.split(':').next())
        .map(str::to_owned)
        .collect();
    assert!(
        !fields.is_empty(),
        "parsed no fields out of `{name}` — the struct moved or changed shape"
    );
    fields
}

/// First-cell code spans of the table rows between `heading` and the next
/// heading of the same or a higher level.
fn table_keys(text: &str, heading: &str) -> BTreeSet<String> {
    let level = heading.chars().take_while(|c| *c == '#').count();
    let mut lines = text.lines().skip_while(|l| l.trim_end() != heading);
    assert!(lines.next().is_some(), "heading `{heading}` not found");
    lines
        .take_while(|l| {
            let hashes = l.chars().take_while(|c| *c == '#').count();
            !(hashes > 0 && hashes <= level && l[hashes..].starts_with(' '))
        })
        .filter_map(|l| l.trim().strip_prefix("| `"))
        .filter_map(|rest| rest.split('`').next())
        .map(str::to_owned)
        .collect()
}

fn assert_same(page: &str, what: &str, code: &BTreeSet<String>, doc: &BTreeSet<String>) {
    let missing: Vec<&String> = code.difference(doc).collect();
    let invented: Vec<&String> = doc.difference(code).collect();
    assert!(
        missing.is_empty() && invented.is_empty(),
        "{page}: the {what} table does not match the code.\n  \
         in the code but undocumented: {missing:?}\n  \
         documented but nonexistent: {invented:?}"
    );
}

/// A reader copies keys off these tables; a key the table lacks cannot
/// be found, and one only the table has is silently ignored at load.
#[test]
fn the_documented_admin_and_brand_keys_are_the_settings_fields() {
    let root = repo_root();

    let admin = std::fs::read_to_string(root.join("docs/admin.md")).expect("read admin.md");
    let documented = table_keys(&admin, "### Config: `[admin]` and `[brand]`");
    assert_same(
        "docs/admin.md",
        "`[admin]` key",
        &settings_fields(&root, "AdminSettings"),
        &documented,
    );

    let console = std::fs::read_to_string(root.join("docs/operator-console.md"))
        .expect("read operator-console.md");
    let (env, keys): (BTreeSet<String>, BTreeSet<String>) = table_keys(&console, "## Branding")
        .into_iter()
        .partition(|k| k.starts_with("RUSTANGO_"));
    assert_same(
        "docs/operator-console.md",
        "`[brand]` key",
        &settings_fields(&root, "BrandSettings"),
        &keys,
    );

    let src =
        std::fs::read_to_string(root.join("crates/rustango/src/tenancy/operator_console/mod.rs"))
            .expect("read operator_console/mod.rs");
    let read: BTreeSet<String> = src
        .split("\"RUSTANGO_OPERATOR_")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .map(|tail| format!("RUSTANGO_OPERATOR_{tail}"))
        .collect();
    assert!(!read.is_empty(), "found no RUSTANGO_OPERATOR_* reads");
    assert_same(
        "docs/operator-console.md",
        "`RUSTANGO_OPERATOR_*` variable",
        &read,
        &env,
    );
}

// =====================================================================
// `docs/models.md` — the full `#[rustango(...)]` attribute reference
// =====================================================================

/// Keys of `pub(crate) const <name>: &[&str]` in a derive source file.
fn derive_keys(root: &Path, file: &str, name: &str) -> BTreeSet<String> {
    let text = std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
    let open = format!("pub(crate) const {name}: &[&str] = &[");
    let keys: BTreeSet<String> = text
        .lines()
        .skip_while(|l| l.trim() != open)
        .skip(1)
        .take_while(|l| l.trim() != "];")
        .filter_map(|l| l.trim().strip_prefix('"')?.split('"').next())
        .map(str::to_owned)
        .collect();
    assert!(!keys.is_empty(), "parsed no keys out of `{name}` in {file}");
    keys
}

/// Every key named in the first cell of the table rows under `heading`:
/// each code span's leading identifier (`index(...)` is `index`).
fn first_cell_keys(text: &str, heading: &str) -> BTreeSet<String> {
    let level = heading.chars().take_while(|c| *c == '#').count();
    let mut lines = text.lines().skip_while(|l| l.trim_end() != heading);
    assert!(lines.next().is_some(), "heading `{heading}` not found");
    lines
        .take_while(|l| {
            let hashes = l.chars().take_while(|c| *c == '#').count();
            !(hashes > 0 && hashes <= level && l[hashes..].starts_with(' '))
        })
        .filter_map(|l| l.trim().strip_prefix('|')?.split('|').next())
        .flat_map(|cell| cell.split('`').skip(1).step_by(2).collect::<Vec<_>>())
        .map(|span| {
            span.chars()
                .take_while(|c| is_ident(*c))
                .collect::<String>()
        })
        .filter(|k| !k.is_empty() && k != "Attribute")
        .collect()
}

/// The page calls this "every key the derive accepts": a key it lacks
/// cannot be found, and one only the page has fails to compile.
#[test]
fn the_documented_model_attributes_are_the_ones_the_derive_accepts() {
    let root = repo_root();
    let page = std::fs::read_to_string(root.join("docs/models.md")).expect("read models.md");

    let mut container = derive_keys(
        &root,
        "crates/rustango-macros/src/model/attrs/container.rs",
        "CONTAINER_ATTR_KEYS",
    );
    // Still parsed, only to refuse it with a pointer to the replacement.
    container.remove("manager");
    assert_same(
        "docs/models.md",
        "model-level attribute",
        &container,
        &first_cell_keys(&page, "### Model-level (on the struct)"),
    );
    assert_same(
        "docs/models.md",
        "field-level attribute",
        &derive_keys(
            &root,
            "crates/rustango-macros/src/model/attrs/field.rs",
            "FIELD_ATTR_KEYS",
        ),
        &first_cell_keys(&page, "### Field-level (on a field)"),
    );
}
