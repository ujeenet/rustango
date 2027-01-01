//! Every suite that needs a service CI must provide is named in the job
//! that provides it.
//!
//! Five families, and each one skips silently when its dependency is
//! absent — so an unnamed suite runs in `postgres_test`, returns early,
//! and prints `ok` having exercised nothing:
//!
//! | family | detected by | job |
//! |---|---|---|
//! | MySQL — `*_mysql_live.rs`, `*_tri.rs` | filename, or a MySQL arm | `mysql_live` |
//! | Redis | `env::var("REDIS_TEST_URL")` | `redis_live` |
//! | S3 | `env::var("RUSTANGO_S3_TEST_…")` | `s3_live` |
//! | S3 and Azure lib tests | `async fn live_…` in `src/storage` | `s3_live` |
//! | PostGIS | filename | `postgis_live` |
//!
//! It was called `every_mysql_arm_runs_in_ci` while already checking
//! S3 and `feature_combos`, and the S3 half used a **frozen literal**
//! rather than reading the directory — so it omitted `s3_live_presign`
//! and would have missed any suite added after it was written. A guard
//! with the shape it exists to prevent. Renamed and generalised
//! together, because the name was the thing making that easy to miss.
//!
//! ## Why this needs a guard at all
//!
//! The three backends are not symmetric in CI, and the asymmetry is
//! invisible from inside a test file:
//!
//! | arm | how it runs | cost of a new suite |
//! |---|---|---|
//! | PostgreSQL | `postgres_test` runs the `--workspace --all-features` nextest archive with `DATABASE_URL` set | nothing — it is picked up automatically |
//! | SQLite | same job, in-memory | nothing |
//! | **MySQL** | `mysql_live` names every target one at a time | **a line in `ci.yml`, or it never runs** |
//!
//! `MYSQL_TEST_URL` is unset in every other job, and a MySQL suite whose
//! URL is unset skips silently by design. So a `*_mysql_live.rs`
//! file that nobody added to the allowlist compiles, reports `ok`, and
//! tests nothing — for as long as it exists.
//!
//! That is not hypothetical. `migrate_fake_initial_mysql_live.rs` and
//! `migrate_reconcile_mysql_live.rs` were written, committed, and then
//! ran in no workflow at all. The second one's own header says "MySQL is
//! the strict dialect here … this is where a broken reconcile actually
//! bites", which is exactly right and exactly why nobody noticed it was
//! never asked.
//!
//! A suite can report green because it was never
//! executed. A glob target (`--test '*_mysql_live'`) would not fix it —
//! the suites need different feature sets (`tenancy`, `mcp`,
//! `jobs-postgres`), so the list has to stay explicit. What can be
//! automated is noticing when the list falls behind the directory.
//!
//! ## The `_tri` half is the sharper edge
//!
//! A `*_mysql_live.rs` suite with no CI line does nothing at all, which
//! at least shows up as a suspiciously fast `0 passed`. A `*_tri.rs`
//! suite with no CI line still runs its PostgreSQL and SQLite arms in
//! `postgres_test` and reports a healthy pass count — while the one arm
//! it was converted to gain never executes.
//!
//! `values_tri`, `regex_tri` and `testkit_matrix_forms_tri` shipped
//! exactly that way: three suites whose entire purpose is to run on all
//! three backends, running on two, looking green. So the guard watches
//! both families.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Repository root, derived from this crate rather than the working
/// directory — `cargo test` and an IDE runner disagree about CWD.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root resolves from the crate manifest directory")
}

/// Is this line a job header — a key at exactly two spaces of indent?
///
/// Keys *inside* a job (`runs-on:`, `steps:`, `env:`) sit at four, so two
/// is unambiguous. The hyphen matters: `deny-examples` is a job, and
/// `[a-z_0-9]+` would silently skip it.
fn is_job_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("  ") else {
        return false;
    };
    if rest.starts_with([' ', '#', '-']) {
        return false;
    }
    let Some(name) = rest.trim_end().strip_suffix(':') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The text of one job, from its header to the next job's.
fn job_block(yaml: &str, job: &str) -> String {
    let needle = format!("\n  {job}:\n");
    let start = yaml
        .find(&needle)
        .unwrap_or_else(|| panic!("no `{job}:` job in ci.yml — this guard is reading the wrong file or the job was renamed"))
        + 1;
    let rest = &yaml[start..];

    let mut offset = 0usize;
    for (i, line) in rest.lines().enumerate() {
        if i > 0 && is_job_header(line) {
            return rest[..offset].to_owned();
        }
        offset += line.len() + 1;
    }
    rest.to_owned()
}

/// One `- run:` command, ending before the next step or comment.
///
/// Splitting matters: the check below asks whether the command that
/// names a target also enables the `mysql` feature, and that question
/// only means anything per command. Trailing comments are cut because
/// several of them mention `--features mysql` in prose, which would
/// otherwise vouch for the step that follows.
fn run_commands(block: &str) -> Vec<String> {
    // Commented-out steps are not steps. Splitting the raw text on
    // `- run:` matched inside `# - run: cargo test …` too, so disabling
    // a step by commenting it out left the guard satisfied by a line
    // that runs nothing — a suite could be switched off and stay
    // "covered". Strip comment lines before splitting.
    let code: String = block
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        // A step may be written `- name: …` on one line and `run:` on
        // the next — `mysql_live` has one already. Splitting only on
        // `- run:` skipped those entirely, so a `--test` target added to
        // a named step would be invisible to this guard. Normalising the
        // bare `run:` key to the list form makes both shapes one shape.
        .map(|l| {
            let t = l.trim_start();
            if t.starts_with("run:") {
                format!("      - {t}")
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    code.split("- run:")
        .skip(1)
        .map(|chunk| {
            // Stop at the next *step*, not at any line that happens to
            // begin with `- `. A `run: |` block is shell, and shell
            // contains such lines — a heredoc, an `echo` of a bullet
            // list. Truncating there cut the command short and lost any
            // `--test` after it. A step starts at a shallower indent
            // than the script it follows, so compare columns.
            let mut cmd = String::new();
            let mut script_indent: Option<usize> = None;
            // `enumerate` because line 0 is the *tail of the `- run:`
            // line itself* (`" cargo test …"`), whose indent is 1. Using
            // it as the script's base made every real step afterwards
            // (indent 6) look like nested script content, so the
            // "stop at the next step" branch could never fire and a
            // chunk ran on into the following steps — silently
            // attributing their `--test` targets to the wrong
            // `--features`. The base has to come from the first line
            // *after* the run line.
            for (n, line) in chunk.lines().enumerate() {
                let indent = line.len() - line.trim_start().len();
                let t = line.trim_start();
                if t.starts_with("- ") {
                    // A list item at or above the step's own indent ends
                    // this command; one nested deeper is script content.
                    // `>=`, not `>`. A script line at the script's *own*
                    // base indent beginning with `- ` — a heredoc line,
                    // an `echo` of a bullet list — is exactly the case
                    // the comment above claims to protect, and `>` broke
                    // the chunk on it. A real next step is always
                    // strictly shallower than the script it follows.
                    match script_indent {
                        Some(base) if indent >= base => {}
                        _ => break,
                    }
                } else if n > 0 && !t.is_empty() && script_indent.is_none() {
                    script_indent = Some(indent);
                }
                cmd.push_str(line);
                cmd.push('\n');
            }
            cmd
        })
        .collect()
}

/// Does this command compile the `mysql` feature in?
///
/// `--all-features` does. So does any `--features` list carrying `mysql`
/// as a whole token — `mysql,testkit` yes, `mysqlish` no.
fn enables_mysql(cmd: &str) -> bool {
    // An archive run executes the `--all-features` build; the partition
    // guard below holds `tests_compile` to that.
    if cmd.contains("--all-features") || is_archive_run(cmd) {
        return true;
    }
    listed_features(cmd).iter().any(|f| f == "mysql")
}

/// Every feature the command's `--features` / `-F` lists name.
fn listed_features(cmd: &str) -> Vec<String> {
    // `--features` and its short form `-F`, and the list may be quoted:
    // `--features "mysql,testkit"` is the same thing as the bare form,
    // and reading the quotes as part of the feature name made a correct
    // workflow look like a missing MySQL arm. These fail *closed* —
    // reporting a gap that is not there — which is the safer direction
    // but still a false alarm someone has to chase.
    ["--features ", "--features=", "-F ", "-F="]
        .iter()
        .flat_map(|flag| cmd.match_indices(flag).map(|(i, m)| i + m.len()))
        .flat_map(|start| {
            cmd[start..]
                .chars()
                .take_while(|c| !c.is_whitespace())
                .filter(|c| !matches!(c, '"' | '\''))
                .collect::<String>()
                .split(',')
                .filter(|f| !f.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Every `--test <target>` in the block, and whether the command naming
/// it actually builds with MySQL.
///
/// The `bool` is the point. A guard that collects
/// target names and nothing else is satisfied by a suite named in a step
/// that does not enable `mysql`, which compiles no `tri_mysql` module
/// and runs no MySQL arm, the guard's own failure mode, one level
/// down. Checking the name is checking a proxy; checking the name
/// alongside the feature set is checking the thing.
fn named_test_targets(block: &str) -> BTreeMap<String, bool> {
    let mut out: BTreeMap<String, bool> = BTreeMap::new();
    for cmd in run_commands(block) {
        let mysql = enables_mysql(&cmd);
        let flagged = cmd.match_indices("--test ");
        let filtered = cmd.match_indices("binary(=");
        for (i, m) in flagged.chain(filtered) {
            let name: String = cmd[i + m.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if name.is_empty() {
                continue;
            }
            // A target run more than once counts as covered if any one
            // of those runs builds MySQL in.
            let e = out.entry(name).or_insert(false);
            *e = *e || mysql;
        }
    }
    out
}

/// Does a suite with this target name have a MySQL arm to run?
///
/// Two families do:
///
/// * `mysql_live` and the `<thing>_mysql_live` family — MySQL-only
///   suites, which do nothing at all without the URL.
/// * the `<thing>_tri` family — tri-dialect suites, whose PostgreSQL and
///   SQLite arms run for free in `postgres_test` but whose `tri_mysql`
///   arm needs `MYSQL_TEST_URL` and therefore needs this job.
///
/// The `_tri` half is not hypothetical either. When this guard was first
/// written it watched only `mysql_live`, and `values_tri`, `regex_tri`
/// and `testkit_matrix_forms_tri` had already shipped with no MySQL line
/// — three converted suites whose whole purpose is to run on all three
/// backends, running on two.
fn has_a_mysql_arm(stem: &str) -> bool {
    stem.ends_with("mysql_live") || stem.ends_with("_tri")
}

/// Source lines that are not `//` comments.
fn code_lines(src: &str) -> impl Iterator<Item = &str> {
    src.lines()
        .map(str::trim_start)
        .filter(|l| !l.starts_with("//"))
}

/// The code has one of `pats`. A quoted mention (a guard's own pattern) is
/// not a call.
fn calls_any(src: &str, pats: &[&str]) -> bool {
    code_lines(src).any(|l| {
        pats.iter()
            .any(|pat| l.match_indices(pat).any(|(i, _)| !l[..i].ends_with('"')))
    })
}

/// The code has a MySQL arm through the testkit's macros or
/// `testkit::matrix::Backend::MySql`.
fn calls_the_mysql_backend(src: &str) -> bool {
    calls_any(
        src,
        &[
            "Backend::MySql",
            "tri_dialect_test!",
            "two_tenants_test!",
            "TwoTenants::<sqlx::MySql>",
            "MySql if \"mysql\"",
        ],
    )
}

/// The code has a MySQL arm, or names the variable it connects with.
fn reaches_mysql(src: &str) -> bool {
    calls_the_mysql_backend(src) || code_lines(src).any(|l| l.contains("\"MYSQL_TEST_URL\""))
}

/// The suite reaches MySQL, whatever its filename. A local `Backend::Mysql`
/// counts here only: under `src/` that is also an enum of the migrations.
fn suite_reaches_mysql(src: &str) -> bool {
    reaches_mysql(src) || calls_any(src, &["Backend::Mysql"])
}

/// Guards that name the services' variables to look for them, and use none.
const GUARDS: [&str; 3] = [
    "docs_live_suite_counts",
    "every_live_suite_runs_in_ci",
    "framework_tables_are_never_hand_built",
];

/// The suite gates on `testkit::matrix::pg_extension(.., "<name>")`,
/// whatever its filename. The arguments may span lines.
fn gates_on_pg_extension(src: &str, name: &str) -> bool {
    let code: String = code_lines(src).collect::<Vec<_>>().join(" ");
    code.match_indices("pg_extension(").any(|(i, m)| {
        let rest = &code[i + m.len()..];
        // Up to the call's own `)`, past nested ones like `.clone()`.
        let mut depth = 0usize;
        let end = rest
            .char_indices()
            .find(|&(_, c)| match c {
                '(' => {
                    depth += 1;
                    false
                }
                ')' if depth == 0 => true,
                ')' => {
                    depth -= 1;
                    false
                }
                _ => false,
            })
            .map_or(rest.len(), |(j, _)| j);
        rest[..end].contains(&format!("\"{name}\""))
    })
}

/// Every integration-test target that has a MySQL arm, here and in the add-on
/// crates of this workspace.
///
/// Only top-level `.rs` files, which is exactly Cargo's auto-target rule.
fn suites_with_a_mysql_arm() -> BTreeSet<String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    [
        "rustango",
        "rustango-schedules",
        "rustango-dynmodels",
        "rustango-telemetry",
    ]
    .iter()
    .flat_map(|name| {
        let dir = crates.join(name).join("tests");
        fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
    })
    .map(|e| e.expect("directory entry").path())
    .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("rs"))
    .filter_map(|p| {
        let stem = p.file_stem()?.to_str()?.to_owned();
        if GUARDS.contains(&stem.as_str()) {
            return None;
        }
        let src = fs::read_to_string(&p).unwrap_or_default();
        (has_a_mysql_arm(&stem) || suite_reaches_mysql(&src)).then_some(stem)
    })
    .collect()
}

fn mysql_live_job() -> String {
    let path = repo_root().join(".github/workflows/ci.yml");
    let yaml =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    job_block(&yaml, "mysql_live")
}

/// The guard.
#[test]
fn every_suite_with_a_mysql_arm_is_named_in_the_ci_job() {
    let on_disk = suites_with_a_mysql_arm();
    let block = mysql_live_job();
    let named = named_test_targets(&block);

    // Both sides must be non-empty, or the comparison below is vacuous
    // and this file becomes the thing it exists to prevent.
    assert!(
        !on_disk.is_empty(),
        "found no `tests/*mysql_live.rs` or `tests/*_tri.rs` files — the directory \
         scan is broken, so a pass here would mean nothing"
    );
    assert!(
        !named.is_empty(),
        "parsed no `--test` targets out of the `mysql_live` job — the block \
         parse is broken, so a pass here would mean nothing.\n\n{block}"
    );

    let missing: Vec<&String> = on_disk.iter().filter(|s| !named.contains_key(*s)).collect();
    assert!(
        missing.is_empty(),
        "these suites have a MySQL arm that is named in no CI step, so it skips on \
         an unset MYSQL_TEST_URL and reports green without ever running:\
         \n\n  {}\n\nA `*_mysql_live` suite does nothing at all without the URL; a \
         `*_tri` suite still runs its PostgreSQL and SQLite arms in `postgres_test`, \
         which is what makes a missing line here so easy to overlook — the suite \
         looks covered.\n\nAdd `binary(=<name>)` to the `-E` filterset of the \
         `mysql_live` job in .github/workflows/ci.yml.",
        missing
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );

    // Named is not the same as run. A step that omits the `mysql`
    // feature compiles no `tri_mysql` module and no MySQL-gated suite,
    // so the target is listed, the job is green, and the arm never
    // executes — the precise failure this guard exists to catch, one
    // level down from where it was looking.
    let unfeatured: Vec<&String> = on_disk
        .iter()
        .filter(|s| named.get(*s) == Some(&false))
        .collect();
    assert!(
        unfeatured.is_empty(),
        "these suites are named in the `mysql_live` job by a step that does not build \
         the `mysql` feature, so the MySQL arm does not exist in the binary that runs:\
         \n\n  {}\n\nAdd `mysql` to that step's `--features`, or use `--all-features`.",
        unfeatured
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}

/// And the reverse: a renamed file must not leave a dangling CI step.
///
/// `cargo test --test <gone>` does fail, so CI would catch this on its
/// own — but it fails as "no target named …" in the middle of a MySQL
/// job, which reads like an infrastructure problem. Naming it here makes
/// a rename obvious at the point it happens.
#[test]
fn every_named_target_with_a_mysql_arm_still_exists() {
    let on_disk = suites_with_a_mysql_arm();
    let block = mysql_live_job();
    let named = named_test_targets(&block);

    let dangling: Vec<&String> = named
        .keys()
        .filter(|n| has_a_mysql_arm(n))
        .filter(|n| !on_disk.contains(*n))
        .collect();
    assert!(
        dangling.is_empty(),
        "the `mysql_live` job names targets with no matching \
         `tests/<name>.rs`:\n\n  {}\n\nThe file was renamed or deleted; update \
         .github/workflows/ci.yml to match.",
        dangling
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}

/// Module path of a source file under `src/`, following `#[path]` includes.
fn lib_module_path(src: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(src).expect("file under src");
    let name = rel.file_name().and_then(|s| s.to_str()).unwrap_or_default();
    let dir = rel.parent().unwrap_or(Path::new(""));
    let mut parts: Vec<String> = dir
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    // `#[path = "x_tests.rs"] mod tests;` in a sibling file names it.
    for sib in std::fs::read_dir(src.join(dir))
        .into_iter()
        .flatten()
        .flatten()
    {
        let p = sib.path();
        let text = fs::read_to_string(&p).unwrap_or_default();
        let mut lines = text.lines();
        while let Some(l) = lines.next() {
            if l.trim() == format!("#[path = \"{name}\"]") {
                let decl = lines.next().unwrap_or_default().trim();
                let m = decl
                    .trim_start_matches("pub(crate) ")
                    .trim_start_matches("pub(super) ")
                    .trim_start_matches("mod ")
                    .trim_end_matches(';');
                let host = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
                if host != "mod" && host != "lib" {
                    parts.push(host.to_owned());
                }
                parts.push(m.to_owned());
                return parts.join("::");
            }
        }
    }
    let stem = rel.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    if stem != "mod" && stem != "lib" {
        parts.push(stem.to_owned());
    }
    parts.join("::")
}

/// Every lib source file whose tests reach MySQL, by module path.
fn lib_modules_with_a_mysql_arm() -> BTreeSet<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = BTreeSet::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            // The testkit's own files define what the others are found by.
            if p.extension().and_then(|s| s.to_str()) != Some("rs")
                || p.ends_with("testkit/matrix.rs")
                || p.ends_with("testkit/two_tenants.rs")
            {
                continue;
            }
            let text = fs::read_to_string(&p).unwrap_or_default();
            if reaches_mysql(&text) {
                out.insert(lib_module_path(&src, &p));
            }
        }
    }
    out
}

/// Literal module prefixes the `mysql_live` job selects from the lib binary.
fn lib_test_prefixes(block: &str) -> Vec<String> {
    let key = "binary(=rustango) & test(/^";
    block
        .match_indices(key)
        .map(|(i, _)| {
            let rest = &block[i + key.len()..];
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                .unwrap_or(rest.len());
            rest[..end].trim_end_matches(':').to_owned()
        })
        // A clause with no literal prefix (an exclusion) selects no module.
        .filter(|p| !p.is_empty())
        .collect()
}

/// Lib test modules with a MySQL arm are selected by the `mysql_live` job,
/// which is the only job that sets `MYSQL_TEST_URL`.
#[test]
fn every_lib_module_with_a_mysql_arm_is_selected_in_the_ci_job() {
    let modules = lib_modules_with_a_mysql_arm();
    let prefixes = lib_test_prefixes(&mysql_live_job());
    assert!(!modules.is_empty(), "the src scan found no MySQL arm");
    assert!(
        !prefixes.is_empty(),
        "parsed no lib filters from `mysql_live`"
    );
    let missing: Vec<&String> = modules
        .iter()
        .filter(|m| {
            !prefixes
                .iter()
                .any(|p| p.starts_with(m.as_str()) || m.starts_with(p.as_str()))
        })
        .collect();
    assert!(
        missing.is_empty(),
        "these lib modules have a MySQL arm the `mysql_live` job never selects:\n\n  {}\n\n\
         Add `(binary(=rustango) & test(/^<module>::/))` to its `-E` filterset.",
        missing
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}

/// The runtime-model tests live in their crate's `src/`, so the job selects the
/// whole package.
#[test]
fn the_runtime_model_crate_runs_in_the_mysql_job() {
    let filter = "| package(=rustango-dynmodels)";
    let block: String = mysql_live_job()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        block.contains(filter),
        "`mysql_live` does not select `package(=rustango-dynmodels)`"
    );
}

/// Naming a suite, and building the `mysql` feature, still is not
/// running it: both jobs need their database URL in `env:`.
///
/// This is the same failure the rest of this file exists to catch, one
/// level up from where it was looking. Delete the two `env:` lines from
/// `mysql_live` and every other guard here stays green — each named
/// suite skips, the `*_mysql_live` files by their own skip branch and
/// the `*_tri` files by `Backend::pool()` returning `None` on an unset
/// var, and the job reports green having executed nothing.
///
/// `DATABASE_URL` in `postgres_test` matters more, not less: it is the
/// single source of every tri-dialect PostgreSQL arm in the tree.
#[test]
fn the_live_jobs_set_the_url_their_suites_read() {
    let path = repo_root().join(".github/workflows/ci.yml");
    let yaml =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));

    for (job, var) in [
        ("mysql_live", "MYSQL_TEST_URL:"),
        ("mysql_live", "MARIADB_TEST_URL="),
        ("mysql_live", "RUSTANGO_REQUIRE_LIVE: mysql\n"),
        ("postgres_test", "DATABASE_URL:"),
        ("s3_live", "RUSTANGO_REQUIRE_LIVE: postgres\n"),
        ("postgis_live", "RUSTANGO_REQUIRE_LIVE: postgres\n"),
        ("live_parallel", "RUSTANGO_REQUIRE_LIVE: postgres,mysql\n"),
        ("doc_examples", "MYSQL_TEST_URL="),
    ] {
        let block = job_block(&yaml, job);
        assert!(
            !block.is_empty(),
            "no `{job}` job found in ci.yml — this guard is reading the wrong text, \
             so a pass would mean nothing"
        );
        assert!(
            block.contains(var),
            "the `{job}` job does not set `{var}` anywhere in its block, so every \
             suite it names skips on the unset variable and the job reports green \
             having run nothing. \
             unset is a skip, and a skip is a pass.\n\n{block}"
        );
    }
}

/// `postgres_test` may skip PostGIS only: its suites run in `postgis_live`,
/// and every other extension suite must run on the pgvector image.
#[test]
fn postgres_test_declares_only_postgis_missing() {
    let path = repo_root().join(".github/workflows/ci.yml");
    let yaml = fs::read_to_string(&path).expect("read ci.yml");
    let declared: Vec<String> = yaml
        .lines()
        .filter_map(|l| {
            l.trim()
                .strip_prefix("RUSTANGO_TEST_MISSING_PG_EXTENSIONS:")
        })
        .map(|v| v.trim().to_owned())
        .collect();
    assert_eq!(
        declared,
        ["postgis"],
        "only `postgres_test` may declare one"
    );
    assert!(
        job_block(&yaml, "postgres_test").contains("RUSTANGO_TEST_MISSING_PG_EXTENSIONS: postgis")
    );
}

/// `postgres_test` and `mysql_live` run the `tests_compile` archive in N
/// partitions. A matrix that skips a number, a filter on the PostgreSQL
/// run, more threads than servers or another archive would leave suites
/// unrun or racing, with every partition green.
#[test]
fn partitioned_jobs_run_the_archive_soundly() {
    let path = repo_root().join(".github/workflows/ci.yml");
    let yaml =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let compile = job_block(&yaml, "tests_compile");
    // PostgreSQL runs everything; MySQL filters to the suites it names.
    for (job, filtered) in [("postgres_test", false), ("mysql_live", true)] {
        let block = job_block(&yaml, job);
        let problems = partition_problems(&block, &compile, filtered);
        assert!(
            problems.is_empty(),
            "`{job}` does not run the archive soundly:\n  {}\n\n{block}",
            problems.join("\n  ")
        );
    }
}

/// `live_parallel` is the one job whose tests land on more than slot 0;
/// a serial profile there would leave the per-slot databases untested.
#[test]
fn live_parallel_runs_more_than_one_slot_on_both_servers() {
    let path = repo_root().join(".github/workflows/ci.yml");
    let yaml = fs::read_to_string(&path).expect("read ci.yml");
    let block = job_block(&yaml, "live_parallel");
    for var in ["DATABASE_URL:", "MYSQL_TEST_URL:"] {
        assert!(block.contains(var), "`live_parallel` sets no `{var}`");
    }
    let cmds = run_commands(&block);
    let run = cmds
        .iter()
        .find(|c| is_archive_run(c))
        .expect("`live_parallel` runs the archive");
    assert!(!run.contains("--profile live"), "serial profile:\n{run}");
    let threads = run
        .split_whitespace()
        .skip_while(|w| *w != "--test-threads" && *w != "-j")
        .nth(1)
        .and_then(|n| n.parse::<u32>().ok());
    assert!(threads.is_some_and(|n| n > 1), "not parallel:\n{run}");
}

/// A `cargo nextest run` from an archive: it builds nothing, it runs what
/// `tests_compile` built with `--workspace --all-features`.
fn is_archive_run(cmd: &str) -> bool {
    cmd.contains("nextest run") && cmd.contains("--archive-file")
}

/// Split a quoted `-E '…'` filterset out of a command.
fn take_filter(cmd: &str) -> (String, Option<String>) {
    if let Some(i) = cmd.find("-E '") {
        let rest = &cmd[i + 4..];
        if let Some(j) = rest.find('\'') {
            let without = format!("{}{}", &cmd[..i], &rest[j + 1..]);
            return (without, Some(rest[..j].to_owned()));
        }
    }
    (cmd.to_owned(), None)
}

/// Everything wrong with a partitioned job, empty when it is sound.
fn partition_problems(job: &str, compile_job: &str, filtered: bool) -> Vec<String> {
    let mut out = Vec::new();

    // `enables_mysql` trusts an archive run to be `--all-features`.
    let builds_all = run_commands(compile_job).iter().any(|c| {
        let tok: Vec<&str> = c.split_whitespace().collect();
        c.contains("nextest archive")
            && tok.contains(&"--workspace")
            && tok.contains(&"--all-features")
    });
    if !builds_all {
        out.push("`tests_compile` does not archive `--workspace --all-features`".into());
    }
    if !job.contains("needs: [gate, tests_compile]") {
        out.push("does not `needs: [gate, tests_compile]`".into());
    }
    let listed: Option<Vec<u32>> = job
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("partition:"))
        .and_then(|v| {
            v.trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .split(',')
                .map(|x| x.trim().parse().ok())
                .collect()
        });

    let cmds = run_commands(job);
    let runs: Vec<&String> = cmds.iter().filter(|c| is_archive_run(c)).collect();
    if runs.is_empty() || (!filtered && runs.len() != 1) {
        out.push(format!("expected one archive run, found {}", runs.len()));
        return out;
    }
    for run in runs {
        // `${{ x }}` as one token, so its inner spaces do not split it.
        let run = run.replace("${{ ", "${{").replace(" }}", "}}");
        let (run, filter) = take_filter(&run);
        if filter.is_some() && !filtered {
            out.push("`-E` narrows a run that must cover the whole archive".into());
        }
        let tok: Vec<&str> = run.split_whitespace().collect();

        // Every token is the command, a known flag, or that flag's value.
        // Anything else (`--test`, a name filter) narrows the run.
        const WITH_VALUE: &[&str] = &[
            "--profile",
            "--archive-file",
            "--workspace-remap",
            "--extract-to",
            "--partition",
            "--test-threads",
        ];
        let mut rest = tok.iter().skip_while(|t| **t != "run").skip(1);
        let mut flags: BTreeMap<&str, &str> = BTreeMap::new();
        while let Some(t) = rest.next() {
            if WITH_VALUE.contains(t) {
                flags.insert(*t, rest.next().copied().unwrap_or(""));
            } else if *t != "--extract-overwrite" && *t != "--no-fail-fast" {
                out.push(format!("unexpected `{t}` narrows or changes the run"));
            }
        }
        if flags.get("--profile") != Some(&"live") {
            out.push("not `--profile live`: the suites share one database per server".into());
        }
        if let Some(threads) = flags.get("--test-threads") {
            // Each slot needs its own server, and the runner that picks it.
            let servers = cmds
                .iter()
                .find_map(|c| c.split_once("db-slots.sh ").map(|(_, args)| args))
                .and_then(|args| args.split_whitespace().last());
            if servers != Some(*threads) {
                out.push(format!("{threads} tests at once on {servers:?} servers"));
            }
            if !job.contains(
                "_LINUX_GNU_RUNNER: ${{ github.workspace }}/.github/scripts/db-slot-runner.sh",
            ) {
                out.push("`db-slot-runner.sh` is not the target runner".into());
            }
        }
        let archive = flags.get("--archive-file").copied().unwrap_or("");
        let file = archive.rsplit('/').next().unwrap_or("");
        if file.is_empty() || !compile_job.contains(file) {
            out.push(format!(
                "`--archive-file {archive}` is not what `tests_compile` builds"
            ));
        }

        // `slice:${{ matrix.partition }}/N` against `partition: [1, …, N]`.
        let spec = flags.get("--partition").copied().unwrap_or("");
        let Some(n) = spec
            .strip_prefix("slice:${{matrix.partition}}/")
            .and_then(|n| n.parse::<u32>().ok())
        else {
            out.push(format!(
                "`--partition {spec}` is not `slice:${{{{ matrix.partition }}}}/N`"
            ));
            continue;
        };
        let want: Vec<u32> = (1..=n).collect();
        if listed.as_ref() != Some(&want) {
            out.push(format!(
                "matrix `partition:` is {listed:?}, but `slice:…/{n}` needs {want:?}"
            ));
        }
    }
    out
}

/// Tests for the parse above, so a green guard means the parse worked
/// rather than that it matched nothing.
mod parser_tests {
    use super::*;

    const SAMPLE: &str = "\
name: CI
on:
  push:
    branches: [main]
jobs:
  fmt:
    runs-on: ubuntu-latest
    steps:
      - run: cargo fmt --all -- --check
  mysql_live:
    runs-on: ubuntu-latest
    env:
      MYSQL_TEST_URL: mysql://x
    steps:
      - run: cargo test -p rustango --features mysql --test alpha_mysql_live
      - run: |
          cargo test -p rustango --features mysql,tenancy --test beta_mysql_live
      - run: cargo test -p rustango --all-features \\
          --test gamma_mysql_live
      # a comment mentioning --features mysql must not vouch for the next step
      - run: cargo test -p rustango --features sqlite --test delta_mysql_live
      - run: cargo test -p rustango --features mysqlish --test epsilon_mysql_live
      # - run: cargo test -p rustango --features mysql --test zeta_mysql_live
      - name: a step whose run: is on the next line
        run: cargo test -p rustango --features mysql --test eta_mysql_live
      - run: cargo test -p rustango --features \"mysql,testkit\" --test theta_mysql_live
      - run: cargo test -p rustango -F mysql --test iota_mysql_live
      - run: |
          echo 'a shell line that looks like a list item:'
          echo '- not a step'
          cargo test -p rustango --features mysql --test kappa_mysql_live
      - run: cargo nextest run --profile live -p rustango --features mysql,testkit --test lambda_tri
      - run: >-
          MYSQL_TEST_URL=mysql://root@x/y
          cargo nextest run --profile live -p rustango --features sqlite --test mu_tri
  deny-examples:
    runs-on: ubuntu-latest
    steps:
      - run: cargo test --test not_mine_mysql_live
";

    #[test]
    fn the_block_stops_at_the_next_job() {
        let block = job_block(SAMPLE, "mysql_live");
        assert!(block.contains("alpha_mysql_live"));
        assert!(
            !block.contains("not_mine_mysql_live"),
            "the block ran past `deny-examples` — a hyphenated job name is not \
             a job header to this parser:\n{block}"
        );
        assert!(
            !block.contains("cargo fmt"),
            "the block started too early:\n{block}"
        );
    }

    #[test]
    fn targets_are_found_in_every_run_shape() {
        let found = named_test_targets(&job_block(SAMPLE, "mysql_live"));
        assert!(
            found.contains_key("alpha_mysql_live"),
            "plain `- run:`: {found:?}"
        );
        assert!(
            found.contains_key("beta_mysql_live"),
            "`run: |` block: {found:?}"
        );
        assert!(
            found.contains_key("gamma_mysql_live"),
            "after a `\\` continuation: {found:?}"
        );
    }

    /// The feature check, which is the half that makes the name mean
    /// something.
    #[test]
    fn a_target_is_only_covered_when_its_step_builds_mysql() {
        let found = named_test_targets(&job_block(SAMPLE, "mysql_live"));

        assert_eq!(
            found.get("alpha_mysql_live"),
            Some(&true),
            "--features mysql"
        );
        assert_eq!(found.get("beta_mysql_live"), Some(&true), "mysql in a list");
        assert_eq!(found.get("gamma_mysql_live"), Some(&true), "--all-features");

        assert_eq!(
            found.get("delta_mysql_live"),
            Some(&false),
            "named by a step building only sqlite — listed, but no MySQL arm exists \
             in that binary: {found:?}"
        );
        assert_eq!(
            found.get("epsilon_mysql_live"),
            Some(&false),
            "`mysqlish` is not `mysql`; the feature must match as a whole token: \
             {found:?}"
        );
    }

    /// Spellings of `--features` that all mean "mysql is compiled in".
    ///
    /// Each of these read as *not* enabling mysql, so a correct workflow
    /// would have been reported as having a missing MySQL arm. They fail
    /// closed rather than open, which is the safer direction — but a
    /// guard that cries wolf on correct input gets ignored, which is the
    /// same end state as one that misses.
    #[test]
    fn every_spelling_of_the_feature_flag_is_understood() {
        let found = named_test_targets(&job_block(SAMPLE, "mysql_live"));
        for (target, how) in [
            ("theta_mysql_live", "a quoted feature list"),
            ("iota_mysql_live", "the short `-F` form"),
            (
                "kappa_mysql_live",
                "a `run: |` block containing a `- ` line",
            ),
        ] {
            assert_eq!(
                found.get(target),
                Some(&true),
                "{how} was not understood as enabling mysql: {found:?}"
            );
        }
    }

    /// A step written `- name:` / `run:` still counts.
    ///
    /// `mysql_live` already contains one such step. Splitting only on
    /// `- run:` missed the shape entirely, so a suite added to a named
    /// step would have been invisible to the guard — the guard's own
    /// blind spot, in the same family as the one it exists to catch.
    #[test]
    fn a_step_with_run_on_its_own_line_counts() {
        let found = named_test_targets(&job_block(SAMPLE, "mysql_live"));
        assert_eq!(
            found.get("eta_mysql_live"),
            Some(&true),
            "a `- name:` + `run:` step was not seen: {found:?}"
        );
    }

    /// A commented-out step runs nothing, so it must not count.
    ///
    /// Splitting the raw block on `- run:` matched inside
    /// `# - run: …` as well, so switching a suite off by commenting its
    /// line out left the guard green — the guard would have vouched for
    /// a step that does not exist.
    #[test]
    fn a_commented_out_step_does_not_count() {
        let found = named_test_targets(&job_block(SAMPLE, "mysql_live"));
        assert!(
            !found.contains_key("zeta_mysql_live"),
            "a commented-out `- run:` was counted as covering the suite: {found:?}"
        );
    }

    /// A comment naming `--features mysql` must not vouch for the step
    /// after it — several real comments in this job do exactly that.
    #[test]
    fn comments_do_not_leak_into_the_next_command() {
        let cmds = run_commands(&job_block(SAMPLE, "mysql_live"));
        assert!(
            cmds.iter().any(|c| c.contains("delta_mysql_live")),
            "the delta step went missing: {cmds:?}"
        );
        assert!(
            !cmds
                .iter()
                .any(|c| c.contains("delta_mysql_live") && enables_mysql(c)),
            "the preceding comment's `--features mysql` vouched for a step that \
             builds sqlite: {cmds:?}"
        );
    }

    /// A chunk must stop at the next step, not swallow it.
    ///
    /// With `script_indent` taken from the run-line tail (indent 1),
    /// every real step at indent 6 counted as nested script, so one
    /// chunk ran on through the rest of the job — and a target named in
    /// a later step was attributed to an earlier step's `--features`.
    /// Here the sqlite step would be read as part of the mysql command.
    #[test]
    fn a_command_does_not_swallow_the_following_step() {
        const JOB: &str = "
  mysql_live:
    steps:
      - run: cargo test -p rustango --features mysql --test alpha_tri
      - run: cargo test -p rustango --features sqlite --test beta_tri
";
        let cmds = run_commands(&job_block(JOB, "mysql_live"));
        let first = cmds
            .iter()
            .find(|c| c.contains("alpha_tri"))
            .expect("the mysql step went missing");
        assert!(
            !first.contains("beta_tri"),
            "the mysql command swallowed the next step, so `beta_tri` \
             would be credited to `--features mysql`: {first:?}"
        );
        assert!(
            cmds.iter()
                .any(|c| c.contains("beta_tri") && !enables_mysql(c)),
            "the sqlite step should stand alone and not build mysql: {cmds:?}"
        );
    }

    /// A multi-line script whose own lines start with `- ` stays whole.
    ///
    /// This is the case the chunker's comment says it protects and the
    /// `indent > base` comparison did not: a bullet line at the
    /// script's own indent ended the command early, losing any
    /// `--test` target after it. No workflow has one today, so the bug
    /// was latent — and the earlier parser tests only covered
    /// single-line `run:` steps, which cannot reach it.
    #[test]
    fn a_bullet_line_inside_a_script_does_not_end_the_command() {
        const JOB: &str = "
  mysql_live:
    steps:
      - run: |
          echo \"steps:\"
          - not a step, just shell output
          cargo test -p rustango --features mysql --test late_tri
      - run: cargo test -p rustango --features sqlite --test other_tri
";
        let cmds = run_commands(&job_block(JOB, "mysql_live"));
        let script = cmds
            .iter()
            .find(|c| c.contains("echo"))
            .expect("the heredoc step went missing");
        assert!(
            script.contains("late_tri"),
            "the bullet line ended the command early, so the `--test` after it was \
             lost — that target would be reported as named in no CI step: {script:?}"
        );
        assert!(
            !script.contains("other_tri"),
            "and it must still stop at the real next step: {script:?}"
        );
    }

    /// `cargo nextest run` lines are read exactly like `cargo test` ones.
    #[test]
    fn nextest_steps_are_read_like_cargo_test() {
        let found = named_test_targets(&job_block(SAMPLE, "mysql_live"));
        assert_eq!(found.get("lambda_tri"), Some(&true), "{found:?}");
        assert_eq!(
            found.get("mu_tri"),
            Some(&false),
            "named without mysql: {found:?}"
        );
    }

    const PG: &str = "
  postgres_test:
    needs: [gate, tests_compile]
    strategy:
      matrix:
        partition: [1, 2, 3]
    env:
      CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER: ${{ github.workspace }}/.github/scripts/db-slot-runner.sh
    steps:
      - run: .github/scripts/db-slots.sh postgres 5
      - run: >-
          cargo nextest run --profile live --test-threads 5
          --archive-file ${{ runner.temp }}/nextest-archive.tar.zst
          --workspace-remap ${{ github.workspace }}
          --partition slice:${{ matrix.partition }}/3
";
    const TC: &str = "      - run: cargo nextest archive --workspace --all-features --archive-file ${{ runner.temp }}/nextest-archive.tar.zst\n";

    #[test]
    fn a_sound_partitioned_run_passes() {
        let block = job_block(PG, "postgres_test");
        assert_eq!(partition_problems(&block, TC, false), Vec::<String>::new());
    }

    /// Each mutation leaves every partition green while running less.
    #[test]
    fn every_way_to_run_less_is_caught() {
        for (from, to, why) in [
            ("[1, 2, 3]", "[1, 2]", "a partition dropped from the matrix"),
            ("/3", "/4", "count raised without the matrix"),
            ("--profile live", "--profile ci", "parallel on one database"),
            ("--partition", "-E 'test(x)' --partition", "a filter"),
            (
                "--test-threads 5",
                "--test-threads 6",
                "more tests than servers",
            ),
            ("db-slot-runner.sh", "other.sh", "every slot on one server"),
            (
                "nextest-archive.tar.zst\n          --workspace",
                "other.tar.zst\n          --workspace",
                "an archive nobody builds",
            ),
            (
                "[gate, tests_compile]",
                "gate",
                "not waiting for the archive",
            ),
        ] {
            assert!(PG.contains(from), "bad mutation {from}");
            let block = job_block(&PG.replace(from, to), "postgres_test");
            assert!(
                !partition_problems(&block, TC, false).is_empty(),
                "missed: {why}"
            );
        }
    }

    const MY: &str = "
  mysql_live:
    needs: [gate, tests_compile]
    strategy:
      matrix:
        partition: [1, 2]
    steps:
      - run: >-
          cargo nextest run --profile live
          --archive-file ${{ runner.temp }}/nextest-archive.tar.zst
          --partition slice:${{ matrix.partition }}/2
          -E 'binary(=alpha_tri) |
            binary(=beta_mysql_live)'
      - run: >-
          MYSQL_TEST_URL=mysql://root@x/y
          cargo nextest run --profile live
          --archive-file ${{ runner.temp }}/nextest-archive.tar.zst
          --partition slice:${{ matrix.partition }}/2
          -E 'binary(=gamma_tri)'
      - run: cargo nextest run --profile live -p rustango --features sqlite --test delta_tri
";

    /// Suites named in an archive run's filterset build with MySQL.
    #[test]
    fn filterset_names_count_as_mysql_runs() {
        let found = named_test_targets(&job_block(MY, "mysql_live"));
        for t in ["alpha_tri", "beta_mysql_live", "gamma_tri"] {
            assert_eq!(found.get(t), Some(&true), "{t}: {found:?}");
        }
        assert_eq!(found.get("delta_tri"), Some(&false), "{found:?}");
    }

    #[test]
    fn a_filtered_job_may_filter_but_not_skip_partitions() {
        let block = job_block(MY, "mysql_live");
        assert_eq!(partition_problems(&block, TC, true), Vec::<String>::new());
        let bad = job_block(&MY.replacen("/2", "/3", 1), "mysql_live");
        assert!(!partition_problems(&bad, TC, true).is_empty());
        let not_all = TC.replace(" --all-features", "");
        assert!(!partition_problems(&block, &not_all, true).is_empty());
    }

    #[test]
    fn hyphenated_job_names_are_headers() {
        assert!(is_job_header("  deny-examples:"));
        assert!(is_job_header("  mysql_live:"));
        assert!(!is_job_header("    runs-on: ubuntu-latest"));
        assert!(!is_job_header("      - run: cargo test"));
        assert!(!is_job_header("  # a comment"));
    }
}

// =====================================================================
// The media live suites.
//
// 22 tests across `media_live` and `media_collections_tags_live` short-
// circuit on a missing env var and report `ok`. `maybe_setup()` needs
// `DATABASE_URL` **and** `RUSTANGO_S3_TEST_{KEY,SECRET,BUCKET}`, and
// only `s3_live` sets both halves. In `postgres_test`
// (`--workspace --all-features`, `DATABASE_URL` set, no S3 vars) all 22
// run, skip, and pass.
//
// Nothing guarded that. Deleting the five `RUSTANGO_S3_TEST_*` lines
// took 22 tests silent with every guard still green, and deleting the
// two `--test` steps went unnoticed too, because `has_a_mysql_arm()`
// only matches `*mysql_live` and `*_tri`.
//
// Not hypothetical: the media router change broke the five `router_*`
// tests in `media_collections_tags_live`, and the local run reported
// them *passing* because the S3 vars were unset. A skip is
// indistinguishable from a pass. Only `s3_live` caught it.
// =====================================================================

/// Every variable `maybe_setup()` reads, set by the job that runs it.
#[test]
fn the_s3_job_sets_every_variable_its_suites_read() {
    let path = repo_root().join(".github/workflows/ci.yml");
    let yaml =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let block = job_block(&yaml, "s3_live");
    assert!(
        !block.is_empty(),
        "no `s3_live` job in ci.yml — this guard is reading the wrong text, so a \
         pass would mean nothing"
    );

    // Missing any one of these makes `maybe_setup()` return `None`, and
    // every test in both media suites returns early printing `ok`.
    //
    // Matched as a **declaration** — a line that is only indentation,
    // the name, a colon and a value — not as a substring. A substring
    // check passes off the shell interpolation in the MinIO setup step
    // (`-e MC_HOST_m=http://$RUSTANGO_S3_TEST_KEY:$RUSTANGO_S3_TEST_SECRET@…`),
    // which contains `RUSTANGO_S3_TEST_KEY:` verbatim. Measured: with
    // the substring form, deleting the env line left this guard green.
    for var in [
        "DATABASE_URL",
        "RUSTANGO_S3_TEST_ENDPOINT",
        "RUSTANGO_S3_TEST_BUCKET",
        "RUSTANGO_S3_TEST_KEY",
        "RUSTANGO_S3_TEST_SECRET",
    ] {
        let declared = block.lines().any(|l| {
            let t = l.trim_start();
            l.len() != t.len() && t.starts_with(&format!("{var}:"))
        });
        assert!(
            declared,
            "the `s3_live` job declares no `{var}:` in its env block. \
             `maybe_setup()` needs all of them, so without it all 22 media live \
             tests skip — and a skipped test prints `ok`, so the job reports green \
             having exercised nothing.\n\n{block}"
        );
    }
}

/// The storage backends' own live tests skip without a server, so `s3_live`
/// names each one and gives them Azurite's variables.
#[test]
fn every_storage_unit_live_test_is_named_in_the_s3_job() {
    let root = repo_root();
    let yaml = fs::read_to_string(root.join(".github/workflows/ci.yml")).expect("read ci.yml");
    let block = job_block(&yaml, "s3_live");
    let cmds = run_commands(&block);
    let mut found = 0;
    for file in ["s3", "azure"] {
        let path = root.join(format!("crates/rustango/src/storage/{file}.rs"));
        let src = fs::read_to_string(&path).expect("read the storage backend");
        for line in code_lines(&src) {
            let Some((name, _)) = line
                .strip_prefix("async fn live_")
                .and_then(|l| l.split_once('('))
            else {
                continue;
            };
            found += 1;
            let test = format!("test(=storage::{file}::tests::live_{name})");
            assert!(
                cmds.iter()
                    .any(|c| c.contains("nextest run") && c.contains(&test)),
                "`s3_live` never runs `{test}`, and it skips in every other job"
            );
        }
    }
    assert!(found > 0, "found no live test in the storage backends");
    for var in ["ACCOUNT:", "CONTAINER:", "ENDPOINT:", "KEY="] {
        let var = format!("RUSTANGO_AZURE_TEST_{var}");
        assert!(block.contains(&var), "`s3_live` does not set `{var}`");
    }
}

/// Every suite that needs an environment-gated service is named by the
/// job that provides it.
///
/// ## Read from the directory, not from a list
///
/// This replaced a frozen literal — `["media_live",
/// "media_collections_tags_live"]` — which did not read `tests/` at all
/// and omitted `s3_live_presign`. A third S3-reading suite added
/// afterwards would have skipped silently with this guard still green.
/// **The guard had the shape it was written to prevent**.
///
/// ## How a suite is detected
///
/// By what it *reads*, not what it is called. A suite that reads
/// `REDIS_TEST_URL` needs Redis whatever its filename; the naming
/// convention is a hint, the env var is the requirement. MySQL also counts
/// the testkit's macros and `Backend::MySql`. PostGIS is matched on filename or a
/// `pg_extension(.., "postgis")` gate, because it has no variable.
///
/// ## Why omission is silent
///
/// Every one of these skips when its dependency is absent, and a
/// skipped test prints `ok`. `postgres_test` sets `DATABASE_URL` and
/// nothing else, so an unnamed suite runs there, finds no Redis / no S3
/// credentials / no PostGIS extension (the image is
/// `pgvector/pgvector:pg16`), returns early, and reports green having
/// exercised nothing. That is why this is worth a
/// guard rather than a convention.
#[test]
fn every_env_gated_live_suite_is_named_in_its_job() {
    let root = repo_root();
    let path = root.join(".github/workflows/ci.yml");
    let yaml =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));

    // (job, how a suite declares it needs that job, human name)
    let families: [(&str, Detect, &str); 4] = [
        ("redis_live", Detect::Reads("REDIS_TEST_URL"), "Redis"),
        // Eight suites with a MySQL arm ran nowhere on MySQL.
        ("mysql_live", Detect::MySqlArm, "MySQL"),
        (
            "s3_live",
            Detect::Reads("RUSTANGO_S3_TEST_"),
            "S3 credentials",
        ),
        (
            "postgis_live",
            Detect::PgExtension("postgis"),
            "the PostGIS extension",
        ),
    ];

    let dir = root.join("crates/rustango/tests");
    let mut problems: Vec<String> = Vec::new();

    for (job, detect, need) in families {
        // Per real command, so a commented-out step or one built without
        // the backend does not count as running the suite.
        let cmds = run_commands(&job_block(&yaml, job));
        let runs = |stem: &str| {
            cmds.iter().any(|c| {
                let words: Vec<&str> = c.split_whitespace().collect();
                let named = words.windows(2).any(|w| w == ["--test", stem])
                    || c.contains(&format!("binary(={stem})"));
                named && (job != "mysql_live" || enables_mysql(c))
            })
        };
        for entry in std::fs::read_dir(&dir).expect("tests/ is readable") {
            let p = entry.expect("dir entry").path();
            let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if p.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            // `*_seed.rs` helpers are `#[ignore]`d on purpose — they
            // populate a bucket for manual inspection and are not tests.
            if stem.ends_with("_seed") {
                continue;
            }
            if GUARDS.contains(&stem) {
                continue;
            }
            let src = fs::read_to_string(&p).unwrap_or_default();
            let needs = match detect {
                // The `env::var("PREFIX` form, so a prefix like
                // `RUSTANGO_S3_TEST_` matches each of its five
                // variables while a mention in prose or a list does
                // not.
                Detect::Reads(var) => src.contains(&format!("env::var(\"{var}")),
                Detect::MySqlArm => suite_reaches_mysql(&src),
                Detect::PgExtension(ext) => stem.contains(ext) || gates_on_pg_extension(&src, ext),
            };
            if needs && !runs(stem) {
                problems.push(format!(
                    "  {stem} needs {need}, but `{job}` does not name `--test {stem}`"
                ));
            }
        }
    }
    problems.sort();

    assert!(
        problems.is_empty(),
        "live suite(s) that no job provides their dependency for:\n{}\n\n\
         Each of these skips when its dependency is missing, and a skipped test \
         prints `ok` — so it runs in `postgres_test` (which sets `DATABASE_URL` and \
         nothing else), returns early, and reports green having exercised nothing.\n\n\
         Add the `--test <name>` line to the job that provides the service.",
        problems.join("\n")
    );
}

/// How a suite declares which service it needs.
#[derive(Clone, Copy)]
enum Detect {
    /// It calls `env::var("<name>")`.
    ///
    /// The **call**, not the bare string. Matching the string alone
    /// flagged `docs_live_suite_counts`, which enumerates the gating
    /// variables in order to count suites per variable and needs none
    /// of the services. A guard that fires on a file merely *naming* a
    /// variable trains people to add exclusions, which is how a
    /// ratchet stops ratcheting.
    Reads(&'static str),
    /// [`suite_reaches_mysql`].
    MySqlArm,
    /// Its filename contains this extension, or it gates on
    /// `testkit::matrix::pg_extension(.., "<name>")`: PostGIS suites skip
    /// on the extension missing, so there is no variable to look for.
    PgExtension(&'static str),
}

/// Naming a suite in a job proves nothing if the job skips ordinary PRs.
/// PRs into `develop` needed the `ci` label, so most merged untested.
#[test]
fn the_gate_opens_for_prs_into_develop() {
    let path = repo_root().join(".github/workflows/ci.yml");
    let yaml =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let code: String = job_block(&yaml, "gate")
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    for clause in [
        "github.event_name != 'pull_request'",
        "github.base_ref == 'main'",
        "github.base_ref == 'develop'",
        "contains(github.base_ref, 'release')",
    ] {
        assert!(
            code.contains(clause),
            "the `gate` job lost `{clause}`:\n{code}"
        );
    }
}

/// The media feature axis is compiled by `feature_combos`.
///
/// The matrix had no `media`, no `storage` and no `uploads`, so a
/// feature-definition change in that area was checked by nothing except
/// `--all-features`. That is how a test file gated on
/// `sqlite, media, testkit` — while `media::router` is behind `admin` —
/// went unnoticed: every media job leaves default features on, and
/// `batteries` drags `admin` in.
#[test]
fn feature_combos_covers_the_media_axis() {
    let path = repo_root().join(".github/workflows/ci.yml");
    let yaml =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let block = job_block(&yaml, "feature_combos");
    assert!(
        !block.is_empty(),
        "no `feature_combos` job in ci.yml — this guard is reading the wrong text"
    );
    assert!(
        block.contains("media"),
        "the `feature_combos` matrix names no `media` combination, so the media \
         feature graph is compiled only by `--all-features`, where every optional \
         feature is on and nothing can be observed to be missing.\n\n{block}"
    );
}

/// No workflow runs a script straight from the network: a moved tag or a
/// compromised `main` would execute in CI unseen.
#[test]
fn no_workflow_pipes_a_download_into_a_shell() {
    let dir = repo_root().join(".github/workflows");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("read workflows") {
        let path = entry.expect("entry").path();
        let text = fs::read_to_string(&path).expect("read workflow");
        // Join `\`-continued lines so a wrapped pipe is still one command.
        let flat = text.replace("\\\n", " ");
        for line in flat.lines().filter(|l| !l.trim_start().starts_with('#')) {
            let squeezed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
            let fetches = squeezed.contains("curl ") || squeezed.contains("wget ");
            let piped = ["| sh", "| bash", "| sudo sh", "| sudo bash"]
                .iter()
                .any(|p| squeezed.contains(p));
            if fetches && piped {
                found.push(format!("{}: {}", path.display(), line.trim()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "download piped into a shell:\n  {}",
        found.join("\n  ")
    );
}

/// Trivy is a pinned release whose checksum is verified before it runs.
#[test]
fn trivy_is_pinned_and_verified() {
    let yaml =
        fs::read_to_string(repo_root().join(".github/workflows/ci.yml")).expect("read ci.yml");
    let block = job_block(&yaml, "trivy");
    assert!(
        block.contains("TRIVY_VERSION:"),
        "no pinned version:\n{block}"
    );
    assert!(
        block.contains("sha256sum -c"),
        "no checksum check:\n{block}"
    );
}

/// Advisories land without a push, so `deny` also runs on a schedule.
#[test]
fn advisories_are_scanned_weekly() {
    let text = fs::read_to_string(repo_root().join(".github/workflows/advisories.yml"))
        .unwrap_or_default();
    assert!(
        text.contains("schedule:") && text.contains("cron:"),
        "no schedule"
    );
    assert!(text.contains("check advisories"), "no advisory check");
    assert!(text.contains("examples"), "examples not scanned");
}

#[test]
fn a_mysql_or_postgis_suite_is_found_by_what_it_calls() {
    assert!(calls_the_mysql_backend(
        "let Some(p) = rustango::testkit::matrix::Backend::MySql.pool().await else {"
    ));
    assert!(!calls_the_mysql_backend(
        "    \"MYSQL_TEST_URL\" => text.contains(\"Backend::MySql.pool()\"),"
    ));
    assert!(!calls_the_mysql_backend(
        "// Backend::MySql is skipped here"
    ));
    for arm in [
        "rustango::tri_dialect_test! {",
        "    crate::two_tenants_test!(scenarios: [rows_stay_home]);",
        "    goldens_apply_live_mysql: MySql if \"mysql\",",
        "    Pool::Mysql(_) => scratch(&mut guards, \"MYSQL_TEST_URL\").await,",
        "for var in [\"MYSQL_TEST_URL\", \"MARIADB_TEST_URL\"] {",
    ] {
        assert!(reaches_mysql(arm), "{arm}");
        assert!(!reaches_mysql(&format!("//! {arm}")), "{arm}");
    }
    assert!(suite_reaches_mysql("fresh(Backend::Mysql, &path).await"));
    assert!(!reaches_mysql("render_file(&file, Backend::Mysql)"));
    assert!(gates_on_pg_extension(
        "if !matrix::pg_extension(&pg.clone().into(), \"postgis\").await {",
        "postgis"
    ));
    assert!(gates_on_pg_extension(
        "matrix::pg_extension(\n    &pool,\n    \"postgis\",\n)",
        "postgis"
    ));
    assert!(!gates_on_pg_extension(
        "matrix::pg_extension(&pool, \"hstore\"); let s = \"postgis\";",
        "postgis"
    ));
}

/// The `[features]` table of this crate's manifest: each feature and the
/// entries it lists (`dep:` and `crate/feature` entries included).
fn manifest_features() -> BTreeMap<String, Vec<String>> {
    let src = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .expect("read Cargo.toml");
    let body: String = src
        .lines()
        .skip_while(|l| l.trim() != "[features]")
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .map(|l| l.split('#').next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = BTreeMap::new();
    let mut rest = body.as_str();
    while let Some(eq) = rest.find('=') {
        let open = eq + rest[eq..].find('[').expect("a feature's value is an array");
        let close = open + rest[open..].find(']').expect("the array closes");
        let entries = rest[open + 1..close]
            .split(',')
            .map(|e| e.trim().trim_matches('"'))
            .filter(|e| !e.is_empty())
            .map(str::to_owned)
            .collect();
        out.insert(rest[..eq].trim().to_owned(), entries);
        rest = &rest[close + 1..];
    }
    out
}

/// The features `roots` turn on, transitively.
fn enabled_features(table: &BTreeMap<String, Vec<String>>, roots: &[String]) -> BTreeSet<String> {
    let mut on = BTreeSet::new();
    let mut todo: Vec<String> = roots.to_vec();
    while let Some(f) = todo.pop() {
        if let Some(entries) = table.get(&f) {
            if on.insert(f) {
                todo.extend(entries.iter().cloned());
            }
        }
    }
    on
}

/// `sqlite_live` runs every `*_sqlite_live` and `*_tri` suite with
/// every feature on but `postgres` and `mysql`.
///
/// The globs pick up new suites, so no list of targets goes stale, and
/// this keeps a new feature in the set.
#[test]
fn sqlite_live_globs_every_suite_on_every_non_backend_feature() {
    let path = repo_root().join(".github/workflows/ci.yml");
    let yaml =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let block = job_block(&yaml, "sqlite_live");
    let tokens = |cmd: &str| -> Vec<String> {
        cmd.split_whitespace()
            .map(|t| t.trim_matches(|c| matches!(c, '"' | '\'')).to_owned())
            .collect()
    };
    let globs = |cmd: &str| -> BTreeSet<String> {
        tokens(cmd)
            .windows(2)
            .filter(|w| w[0] == "--test")
            .map(|w| w[1].clone())
            .collect()
    };
    let commands = run_commands(&block);
    let cmd = commands
        .iter()
        .find(|c| {
            let g = globs(c);
            g.contains("*_sqlite_live") && g.contains("*_tri")
        })
        .unwrap_or_else(|| {
            panic!(
                "no `sqlite_live` step runs `--test '*_sqlite_live' --test '*_tri'`. Without \
                 the globs every new suite needs a hand-written line there, and most never \
                 got one."
            )
        });
    assert!(
        tokens(cmd).iter().any(|t| t == "--no-default-features"),
        "the `sqlite_live` glob step must pass `--no-default-features`, or `postgres` is on \
         and the `not(postgres)` paths it exists for compile out"
    );

    let table = manifest_features();
    assert!(
        table.contains_key("sqlite") && table.contains_key("postgres"),
        "parsed no [features] table from Cargo.toml — this guard is reading the wrong text"
    );
    let on = enabled_features(&table, &listed_features(cmd));
    let backends = ["postgres", "mysql"];
    let missing: Vec<&String> = table
        .keys()
        .filter(|f| !f.starts_with('_') && *f != "default" && !backends.contains(&f.as_str()))
        .filter(|f| !on.contains(*f))
        .collect();
    let leaked: Vec<&str> = backends.into_iter().filter(|b| on.contains(*b)).collect();
    assert!(
        missing.is_empty(),
        "`sqlite_live` builds without feature(s) {missing:?}, so a suite gated on them \
         compiles to nothing and passes. Add them to its `--features`."
    );
    assert!(
        leaked.is_empty(),
        "`sqlite_live` turns on {leaked:?}; the job is the run without them."
    );
}
