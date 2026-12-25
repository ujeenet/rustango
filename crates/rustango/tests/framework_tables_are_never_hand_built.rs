//! A test never hand-builds a framework table.
//!
//! The live suites share one PostgreSQL and one MySQL database. A test
//! that builds `rustango_users` from its own DDL or its own model leaves
//! a table the next suite's `migrate_framework` keeps (`IF NOT EXISTS`),
//! and that suite then fails on a column the copy lacks. Build framework
//! tables with `testkit`; a test that needs another shape uses a scratch
//! database and is listed below with its reason. Files that never reach a
//! server database are not checked.

use std::collections::BTreeSet;
use std::path::Path;

/// `(file, table, why)` for tests allowed to build a framework table themselves.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "registry_role_schema_shadow_live.rs",
        "rustango_orgs",
        "a decoy copy in a role-named schema of a scratch database",
    ),
    ("test_db_tri.rs", "rustango_users", "SQLite only"),
    (
        "queryset_rel_m2m_gfk_live.rs",
        "rustango_content_types",
        "SQLite in-memory pool",
    ),
    (
        "sso_link_tri.rs",
        "rustango_sso_providers",
        "restores the framework table in the same scenario",
    ),
    (
        "sso_policy_tri.rs",
        "rustango_sso_providers",
        "restores the framework table in the same scenario",
    ),
    (
        "sso_policy_tri.rs",
        "rustango_sso_links",
        "restores the framework table in the same scenario",
    ),
    (
        "migrate_tenant_storage_live.rs",
        "rustango_users",
        "scratch databases",
    ),
    (
        "manage_live.rs",
        "rustango_users",
        "a copy in a tenant run, dropped by the same test",
    ),
    (
        "jobs_history_tri.rs",
        "rustango_job_runs",
        "a wrong table on purpose; every scenario's setup drops it",
    ),
    (
        "admin_inline_writes_tri.rs",
        "rustango_admin_users",
        "an app's own model of the table; testkit builds it, plus one nullable column",
    ),
];

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

/// Every `table = "rustango_*"` the framework's own models declare.
fn framework_tables() -> BTreeSet<String> {
    let mut files = Vec::new();
    rust_files(&crate_dir().join("src"), &mut files);
    let mut tables = BTreeSet::new();
    for file in files {
        let src = std::fs::read_to_string(&file).expect("read src");
        for name in declared_tables(&src) {
            tables.insert(name);
        }
    }
    tables
}

/// Tables named by a model's `table = "..."`, not a `let table = "..."`.
fn declared_tables(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in code_lines(src) {
        let mut rest = line;
        while let Some(at) = rest.find("table = \"") {
            let is_let = rest[..at].ends_with("let ");
            rest = &rest[at + "table = \"".len()..];
            if is_let {
                continue;
            }
            if let Some(end) = rest.find('"') {
                out.push(rest[..end].to_owned());
            }
        }
    }
    out
}

/// Tables named right after `CREATE TABLE`, past `IF NOT EXISTS`, a schema
/// and quotes.
fn created_tables(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in code_lines(src) {
        let mut rest = line;
        while let Some(at) = rest.find("CREATE TABLE ") {
            rest = &rest[at + "CREATE TABLE ".len()..];
            let name = rest.trim_start_matches("IF NOT EXISTS ");
            let name: String = name
                .chars()
                .take_while(|c| c.is_alphanumeric() || "_.`\"\\{}".contains(*c))
                .collect();
            let name = name.rsplit('.').next().unwrap_or_default();
            out.push(name.trim_matches(|c| "`\"\\".contains(c)).to_owned());
        }
    }
    out
}

/// Can this file reach the shared PostgreSQL or MySQL database?
fn reaches_a_server(src: &str) -> bool {
    [
        "DATABASE_URL",
        "MYSQL_TEST_URL",
        "tri_dialect_test",
        "matrix::Backend",
    ]
    .iter()
    .any(|k| src.contains(k))
}

fn code_lines(src: &str) -> impl Iterator<Item = &str> {
    src.lines().filter(|l| !l.trim_start().starts_with("//"))
}

#[test]
fn no_test_builds_a_framework_table_by_hand() {
    let framework = framework_tables();
    assert!(
        framework.contains("rustango_users") && framework.len() > 20,
        "the scan of src/ found too few framework tables: {framework:?}"
    );
    let mut files = Vec::new();
    rust_files(&crate_dir().join("tests"), &mut files);
    let mut offenders = Vec::new();
    for file in files {
        let src = std::fs::read_to_string(&file).expect("read test");
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        // This file names the keys and spellings it scans for.
        if !reaches_a_server(&src) || name == "framework_tables_are_never_hand_built.rs" {
            continue;
        }
        let built = declared_tables(&src)
            .into_iter()
            .chain(created_tables(&src));
        for table in built.filter(|t| framework.contains(t)) {
            if !ALLOWED.iter().any(|(f, t, _)| *f == name && *t == table) {
                offenders.push(format!("{name}: {table}"));
            }
        }
    }
    offenders.sort();
    offenders.dedup();
    assert!(
        offenders.is_empty(),
        "build framework tables with `testkit` (or a scratch database \
         listed in ALLOWED): {offenders:?}"
    );
}

#[test]
fn the_scan_sees_each_spelling() {
    let src = "#[rustango(table = \"rustango_users\")]\n\
               let table = \"rustango_roles\";\n\
               \"CREATE TABLE IF NOT EXISTS `rustango_users` (id INT)\"\n\
               r#\"CREATE TABLE public.\"rustango_orgs\" AS SELECT 1\"#\n\
               // CREATE TABLE rustango_roles (id INT)\n";
    assert_eq!(declared_tables(src), ["rustango_users"]);
    assert_eq!(created_tables(src), ["rustango_users", "rustango_orgs"]);
}

/// The code of `src` before its unit tests, comments left out.
fn before_tests(src: &str) -> String {
    let code: Vec<&str> = code_lines(src)
        .take_while(|l| !l.starts_with("mod tests {"))
        .collect();
    code.join("\n")
}

/// Text that runs SQL written by hand.
const BY_HAND: [&str; 10] = [
    "raw_execute",
    "raw_query",
    "raw_insert_id",
    "raw_write",
    "raw_sql",
    "write_on(",
    "run_on(",
    "execute_unprepared",
    "::query",
    "CREATE TABLE",
];

/// The queue's tables and statements come from the ORM, so every backend
/// gets them from one place.
#[test]
fn the_job_queue_writes_no_sql_by_hand() {
    let mut files = Vec::new();
    rust_files(&crate_dir().join("src/jobs"), &mut files);
    assert!(files.len() > 5, "the job queue moved: {files:?}");
    let mut found = Vec::new();
    for file in &files {
        let src = std::fs::read_to_string(file).expect("read src");
        for line in before_tests(&src).lines() {
            if BY_HAND.iter().any(|raw| line.contains(raw)) {
                found.push(format!("{}: {}", file.display(), line.trim()));
            }
        }
    }
    assert!(found.is_empty(), "use the ORM:\n{}", found.join("\n"));
}
