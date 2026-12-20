//! Every published page must be backed by a test, and the untested backlog
//! may only shrink.
//!
//! A docs audit in September 2026 found 107 places where a page and the code
//! it describes disagreed. The four worst pages — `manage.md`,
//! `getting-started.md`, `orm.md`, `security.md`, 37 findings between them —
//! all had no backing test.
//!
//! Don't read that as proof that tests prevent defects. It is confounded at
//! least three ways: the biggest pages attract both more findings and less
//! coverage, those two are also the oldest and most-edited pages, and the
//! reviewers could see which pages had tests. It points where to spend effort,
//! which is the same direction "the biggest pages are the worst" points.
//!
//! The argument for this test doesn't rest on the correlation anyway. Prose is
//! reviewed by reading it, and
//! reading is exactly the check that a confidently-worded wrong sentence
//! passes. `fetch_pool()` sat in the README's headline example for two
//! releases after the rename; `.execute(&pool)` appears eleven times in
//! `orm.md` and has never existed. Both read fine.
//!
//! So this is a test instead. It enforces two things:
//!
//! 1. **Coverage.** A published page has a backing test, or an entry in
//!    [`UNBACKED`] recording that it doesn't. Adding a page with neither
//!    fails. This is a ratchet: a page listed in `UNBACKED` that *has*
//!    acquired a test also fails, so the list cannot silently go stale.
//!
//! 2. **A fence budget.** A page in `UNBACKED` may not gain Rust examples.
//!    The recorded number is what it had when the backlog was taken; adding
//!    a twelfth untested snippet to a page with eleven fails. New examples
//!    go on pages that compile them, or they come with a backing test.
//!
//! ## Declaring a backing test
//!
//! Put this in the test's module docs — the convention predates this file and
//! roughly twenty tests already follow it:
//!
//! ```text
//! //! Backing test for `docs/auth-jwt.md` — standalone HS256 JWTs.
//! ```
//!
//! The page name is what links them. A test may declare more than one page,
//! and a page may be declared by more than one test.
//!
//! ## Paying the backlog down
//!
//! Write a test that exercises the page's examples against the real API,
//! declare it with the header above, then delete that page's `UNBACKED` row.
//! This test will tell you if you delete the wrong one.
//!
//! Prefer a compile gate where the examples are illustrative rather than
//! runnable — see `examples/getting_started_blog/tests/guide_crud_compiles.rs`,
//! which is wired into the `sqlite_litmus` CI job and so also catches a
//! Postgres-only method presented as portable.
//!
//! Run: `cargo test -p rustango --test docs_contract`

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Published pages with no backing test, and the number of Rust fences each
/// had when the backlog was recorded (2026-09-13, workspace 0.57.0).
///
/// **This list may only shrink.** Entries are the documentation debt: 157
/// Rust examples that nothing compiles or runs. Ordered worst-first.
const UNBACKED: &[(&str, usize)] = &[
    // `security.md` came off in #1443 — `admin_csrf_sqlite_live.rs`
    // backs its CSRF section, which is the claim that was wrong.
    // `orm.md` is compiled fence by fence (`docs_compile_orm.rs`), and
    // `serializers.md` came off with its `#[serde(...)]` section.
    // `getting-started.md` came off with Step 14: `getting_started_blog/tests/auth_flow.rs`.
    ("urls.md", 10),
    // `admin.md` moved to `admin_frame_doc.rs`, which keeps its limit of 9.
    ("manage.md", 8),
    ("query-method.md", 4),
    ("operator-console.md", 1),
    // `why-rustango.md` came off with its Laravel comparison: `why_rustango_doc.rs`
    // compiles the page's Rust examples.
    // `scaffolding.md` came off this list in #1421, which holds its
    // `--features` table to what `cargo rustango new --help` prints.
    ("addon-crates.md", 0),
    ("benchmarks.md", 0),
    // A table of links to the pages that hold the code; no examples of its own.
    ("common-tasks.md", 0),
    ("glossary.md", 0),
    ("migrations.md", 0),
    // Engine v2 guides. Prose, tables and JSON examples; the data-steps page holds four Rust examples.
    ("migrations-v2-operations.md", 0),
    ("migrations-v2-data-steps.md", 4),
    ("migrations-v2-adopt.md", 0),
    ("migrations-v2-rollback.md", 0),
    ("migrations-v2-switch.md", 0),
    // Added when #1391 published the page. Pure prose, links and a table —
    // a zero row rather than a carve-out for fence-less pages, so that a
    // Rust example added here later is still caught by the budget.
    ("release-notes.md", 0),
    // A roadmap and a status table: prose and links, no Rust examples.
    ("roadmap.md", 0),
    // The schema-alias guide: one Rust model example, the rest is TOML, prose and links.
    ("schema-aliases.md", 1),
    // Runtime models: reflected tables; the examples need a live catalog.
    ("runtime-models.md", 5),
    // Video links and short descriptions, no Rust examples.
    ("videos.md", 0),
];

fn repo_root() -> PathBuf {
    // crates/rustango/tests/ -> repo root
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repo root")
        .to_path_buf()
}

/// Pages listed in `docs/index.toml`, i.e. the ones readers actually see.
fn published_pages(root: &Path) -> BTreeSet<String> {
    let toml =
        std::fs::read_to_string(root.join("docs/index.toml")).expect("docs/index.toml is readable");
    let mut pages = BTreeSet::new();
    let mut in_list = false;

    for line in toml.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if line.starts_with("pages") {
            in_list = true;
        }
        if in_list {
            let mut rest = line;
            while let Some(open) = rest.find('"') {
                let after = &rest[open + 1..];
                let Some(close) = after.find('"') else { break };
                let value = &after[..close];
                if value.ends_with(".md") {
                    pages.insert(value.to_string());
                }
                rest = &after[close + 1..];
            }
            if line.contains(']') {
                in_list = false;
            }
        }
    }

    assert!(!pages.is_empty(), "parsed no pages out of docs/index.toml");
    pages
}

/// Walk every `.rs` under `crates/`, skipping build output.
fn rust_sources(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name == "target" || name == "node_modules" || name == ".git" {
                continue;
            }
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// page name -> the tests declaring `Backing test for `docs/<page>``.
fn backing_tests(root: &Path) -> BTreeMap<String, Vec<String>> {
    let mut files = Vec::new();
    rust_sources(&root.join("crates"), &mut files);

    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        // The declaration lives in the module header; don't scan whole files.
        let head: String = text.lines().take(40).collect::<Vec<_>>().join("\n");
        if !head.contains("acking test for") {
            continue;
        }
        let rel = file
            .strip_prefix(root)
            .unwrap_or(&file)
            .display()
            .to_string();

        let mut rest = head.as_str();
        while let Some(at) = rest.find("docs/") {
            let after = &rest[at + 5..];
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'))
                .unwrap_or(after.len());
            let candidate = &after[..end];
            if candidate.ends_with(".md") {
                map.entry(candidate.to_string())
                    .or_default()
                    .push(rel.clone());
            }
            rest = &after[end..];
        }
    }
    map
}

/// Count ```rust / ```rs fences, ignoring anything inside a fence.
fn rust_fences(markdown: &str) -> usize {
    let mut count = 0;
    let mut inside = false;

    for line in markdown.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("```") else {
            continue;
        };
        if inside {
            inside = false;
            continue;
        }
        inside = true;
        let lang = rest
            .split(|c: char| c == ',' || c.is_whitespace())
            .next()
            .unwrap_or("");
        if lang == "rust" || lang == "rs" {
            count += 1;
        }
    }
    count
}

#[test]
fn every_published_page_is_backed_or_declared_unbacked() {
    let root = repo_root();
    let published = published_pages(&root);
    let backed = backing_tests(&root);
    let declared: BTreeMap<&str, usize> = UNBACKED.iter().copied().collect();

    let mut undeclared = Vec::new();
    for page in &published {
        if backed.contains_key(page.as_str()) || declared.contains_key(page.as_str()) {
            continue;
        }
        undeclared.push(page.clone());
    }

    let rows: Vec<String> = undeclared
        .iter()
        .map(|page| {
            let fences = std::fs::read_to_string(root.join("docs").join(page))
                .map(|t| rust_fences(&t))
                .unwrap_or(0);
            format!("    (\"{page}\", {fences}),")
        })
        .collect();

    assert!(
        undeclared.is_empty(),
        "these published pages have no backing test and are not in UNBACKED:\n  {}\n\n\
         THIS IS EXPECTED IF YOU JUST ADDED A PAGE. Publishing a page is a \
         decision this test makes you state, not a bug in the test.\n\n\
         Pick one:\n\n\
         (a) Back it with a test — preferred. Put this in the test's module header:\n\
         \x20      //! Backing test for `docs/<page>`\n\n\
         (b) Declare the debt. Paste into UNBACKED in this file:\n\n{}\n\n\
         A zero-fence page (pure prose, links, tables) is a fine (b) — the row \
         costs nothing and makes the fence budget meaningful, so if anyone later \
         adds a Rust example to it the ratchet catches that.",
        undeclared.join("\n  "),
        rows.join("\n"),
    );
}

#[test]
fn unbacked_list_does_not_go_stale() {
    let root = repo_root();
    let backed = backing_tests(&root);
    let published = published_pages(&root);

    let mut now_backed = Vec::new();
    let mut unpublished = Vec::new();

    for (page, _) in UNBACKED {
        if let Some(tests) = backed.get(*page) {
            now_backed.push(format!("{page} — backed by {}", tests.join(", ")));
        }
        if !published.contains(*page) {
            unpublished.push(*page);
        }
    }

    assert!(
        now_backed.is_empty(),
        "these pages have a backing test but are still listed in UNBACKED:\n  {}\n\n\
         Delete their rows — the backlog is meant to shrink, and a stale entry \
         hides the win.",
        now_backed.join("\n  "),
    );

    assert!(
        unpublished.is_empty(),
        "UNBACKED lists pages that docs/index.toml does not publish: {unpublished:?}\n\
         Remove them; unpublished pages are not part of this contract.",
    );
}

#[test]
fn unbacked_pages_gain_no_new_examples() {
    let root = repo_root();
    let mut over_budget = Vec::new();

    for (page, budget) in UNBACKED {
        let path = root.join("docs").join(page);
        let Ok(text) = std::fs::read_to_string(&path) else {
            panic!("UNBACKED names a page that does not exist: docs/{page}");
        };
        let actual = rust_fences(&text);
        if actual > *budget {
            over_budget.push(format!(
                "docs/{page}: {actual} Rust fences, budget {budget} (+{})",
                actual - budget
            ));
        }
    }

    assert!(
        over_budget.is_empty(),
        "untested pages gained Rust examples:\n  {}\n\n\
         A page with no backing test may not accumulate more unverified code. \
         Either write the backing test and remove the page from UNBACKED, or \
         put the example on a page that compiles its snippets.\n\
         Lowering a budget after deleting examples is fine — raising one is the \
         thing this test exists to stop.",
        over_budget.join("\n  "),
    );
}

#[test]
fn budgets_match_reality_when_lower() {
    // If a page has fewer fences than its budget, the budget is stale and
    // should be tightened — otherwise the ratchet has slack in it.
    let root = repo_root();
    let mut slack = Vec::new();

    for (page, budget) in UNBACKED {
        let path = root.join("docs").join(page);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let actual = rust_fences(&text);
        if actual < *budget {
            slack.push(format!(
                "docs/{page}: {actual} fences, budget still {budget}"
            ));
        }
    }

    assert!(
        slack.is_empty(),
        "these budgets are looser than the page needs:\n  {}\n\n\
         Tighten them to the current count so the ratchet keeps its grip.",
        slack.join("\n  "),
    );
}

/// The "Temporary tables" section of `orm.md` names API that exists, and
/// the log target `logging.md` lists for it is the one the code emits.
#[test]
fn temporary_tables_docs_match_the_code() {
    let root = repo_root();
    let read =
        |p: &str| std::fs::read_to_string(root.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
    let orm = read("docs/orm.md");
    let start = orm
        .find("### Temporary tables")
        .expect("orm.md has a Temporary tables section");
    let rest = &orm[start + 3..];
    let section = &rest[..rest.find("\n#").unwrap_or(rest.len())];
    let code = read("crates/rustango/src/sql/temp.rs") + &read("crates/rustango/src/query/mod.rs");
    for (doc, src) in [
        ("TempConn::open", "pub async fn open("),
        ("t.create::<", "pub async fn create<"),
        ("t.finish()", "pub async fn finish("),
        ("t.analyze::<", "pub async fn analyze<"),
        ("insert_from", "pub fn insert_from("),
        ("TempTableError::Reopened", "Reopened {"),
        ("NotPermitted", "NotPermitted {"),
        ("ShadowsTable", "ShadowsTable {"),
        ("tmp_", "tmp_"),
    ] {
        assert!(
            section.contains(doc),
            "the Temporary tables section no longer names `{doc}`"
        );
        assert!(
            code.contains(src),
            "`{doc}` is documented but `{src}` is gone from the code"
        );
    }
    let logging = read("docs/logging.md");
    assert!(
        logging.contains("| `rustango::sql::temp` |"),
        "logging.md lost the temp-table target"
    );
    assert!(read("crates/rustango/src/sql/temp.rs").contains("target: \"rustango::sql::temp\""));
}

/// Tenancy and auth claims that 0.90.0 changed: config structs are
/// `#[non_exhaustive]`, the pool defaults, MySQL tenant TLS and collation,
/// and a `JwtLifecycle` built outside the routers needs a JTI store.
#[test]
fn tenancy_and_auth_docs_match_the_code() {
    let root = repo_root();
    let read =
        |p: &str| std::fs::read_to_string(root.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");

    // A struct literal for a `#[non_exhaustive]` config does not compile.
    let pages = published_pages(&root);
    for page in &pages {
        let text = read(&format!("docs/{page}"));
        for ty in [
            "TenantPoolsConfig",
            "MemberAuthConfig",
            "DbServerSpec",
            "CreateTenantOpts",
            "CsrfConfig",
            "LoginLimits",
            "LoginRequiredConfig",
        ] {
            assert!(
                !text.contains(&format!("{ty} {{")) && !text.contains(&format!("{ty}{{")),
                "{page} builds `{ty}` with a struct literal; use `{ty}::default()` and `with_*`"
            );
        }
    }

    let pools = flat(&read("crates/rustango/src/tenancy/pools.rs"));
    let tenancy = flat(&read("docs/tenancy.md"));
    for (doc, src) in [
        (
            "Up to 64 database-mode pools and 16 schema-mode tenants",
            "max_cached_database_pools: 64,",
        ),
        (
            "Up to 64 database-mode pools and 16 schema-mode tenants",
            "max_cached_scoped_pools: 16,",
        ),
        (
            "16 connections per database-mode pool",
            "database_pool_max_connections: 16,",
        ),
        (
            "3 in the queries pool and 1 in the held pool",
            "scoped_pool_max_connections: 3,",
        ),
        (
            "3 in the queries pool and 1 in the held pool",
            "scoped_held_pool_max_connections: 1,",
        ),
        (
            "with_schema_tenant_roles(false)",
            "with_schema_tenant_roles =>",
        ),
        (
            "all three refuse a tenant in maintenance",
            "pub async fn ddl_pool(",
        ),
        ("TenantPools::url_template", "pub fn url_template("),
        ("tab or line break", "holds a tab or line break"),
    ] {
        assert!(tenancy.contains(doc), "tenancy.md no longer says `{doc}`");
        assert!(
            pools.contains(src),
            "tenancy.md says `{doc}` but `{src}` is gone"
        );
    }

    let tdb = flat(&read("docs/tenant-databases.md"));
    assert!(tdb.contains("utf8mb4_unicode_ci"));
    assert!(read("crates/rustango/src/sql/pool.rs")
        .contains("MYSQL_CONNECTION_COLLATION: &str = \"utf8mb4_unicode_ci\""));
    assert!(tdb.contains("caching_sha2_password") && tdb.contains("--tls prefer"));
    assert!(read("crates/rustango/src/tenancy/db_server.rs")
        .contains("TLS is off: MySQL 8 caching_sha2_password logins, such as each new tenant"));

    // Every example that builds a `JwtLifecycle` gives it a store.
    for page in ["security.md", "auth-jwt-api.md", "auth-backends.md"] {
        let text = read(&format!("docs/{page}"));
        for fence in text.split("```rust").skip(1) {
            let fence = fence.split("```").next().unwrap_or("");
            if fence.contains("JwtLifecycle::new(") {
                assert!(
                    fence.contains(".with_jti_store("),
                    "{page}: a `JwtLifecycle::new` example has no `.with_jti_store(..)`; \
                     outside the routers it refuses every token"
                );
            }
        }
    }
    assert!(read("crates/rustango/src/tenancy/jwt_lifecycle.rs")
        .contains("pub fn with_jti_store(mut self, store: Arc<dyn JtiStore>) -> Self"));
}

/// `api-conventions.md` tells readers to branch on database errors through
/// the `ExecError` helpers; they must exist under those names.
#[test]
fn the_exec_error_helpers_the_docs_name_exist() {
    let root = repo_root();
    let read =
        |p: &str| std::fs::read_to_string(root.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
    let error = read("crates/rustango/src/sql/error.rs");
    let conventions = read("docs/api-conventions.md");
    for helper in ["is_not_found", "is_unique_violation", "db_code"] {
        assert!(
            error.contains(&format!("pub fn {helper}(")),
            "`ExecError::{helper}` is gone from sql/error.rs"
        );
        assert!(
            conventions.contains(&format!("e.{helper}()")),
            "api-conventions.md no longer names `e.{helper}()`"
        );
    }
}
