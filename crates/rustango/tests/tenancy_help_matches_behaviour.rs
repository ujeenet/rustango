//! `--help` must not describe behaviour the code does not have.
//!
//! Two lines had drifted, in opposite directions, and `docs/manage.md`
//! and `docs/mcp.md` were correct about both. So a reader who trusted
//! `--help` over the guide got the wrong answer twice — which is the
//! reverse of the usual drift and the reason this is worth pinning:
//! help text is read far more often than a guide, and nothing compiles
//! it against the parser it describes.
//!
//! ## Required features
//!
//! The real assertions need `tenancy,manage`, and the `create-user-key`
//! one also needs `mcp` — that help block is gated, so the line it
//! checks is not emitted without it.
//!
//! A gated test file reports `running 0 tests … ok` when the features
//! are off, which is a green that asserted nothing. Someone editing help
//! strings runs exactly this file, so that green is worst where it is
//! most likely. `feature_summary` below is always compiled, so the run
//! always names what did and did not happen instead of being silent.
//!
//! It does not *fail* when the features are off: `manage` is in
//! `batteries` but `tenancy` is not, so a plain `cargo test -p rustango`
//! has one and not the other, and failing there would break the most
//! common local command to report a configuration that is fine.

#[cfg(all(feature = "manage", feature = "tenancy"))]
use std::fs;

#[cfg(all(feature = "tenancy", feature = "manage"))]
use rustango::tenancy::manage::write_help;

/// Always compiled. Names the feature set so a run that asserts nothing
/// says so, rather than printing `0 tests … ok`.
#[test]
fn feature_summary() {
    let gated = cfg!(all(feature = "tenancy", feature = "manage"));
    let mcp = cfg!(feature = "mcp");
    println!(
        "help guard: tenancy+manage = {gated}, mcp = {mcp} — \
         {} assertion(s) active",
        usize::from(gated) + usize::from(gated && mcp)
    );
    assert!(
        !(mcp && !gated),
        "`mcp` without `tenancy,manage` cannot happen — if it does, the \
         cfg on this file is wrong and the guard is silently inert"
    );
}

#[cfg(all(feature = "tenancy", feature = "manage"))]
fn help() -> String {
    let project = tempfile::tempdir().expect("tempdir");
    help_in(&project.path().join("migrations"))
}

/// The help of the project whose migrations dir is `dir`.
#[cfg(all(feature = "tenancy", feature = "manage"))]
fn help_in(dir: &std::path::Path) -> String {
    let mut buf: Vec<u8> = Vec::new();
    write_help(&mut buf, dir).expect("write_help");
    String::from_utf8(buf).expect("help is utf-8")
}

/// An engine v2 project lists the `dbmigrate` verbs it runs, not the
/// engine v1 ones that refuse it; an engine v1 project keeps `migrate`.
#[cfg(all(feature = "tenancy", feature = "manage"))]
#[test]
fn migration_help_follows_the_project_engine() {
    let project = tempfile::tempdir().expect("tempdir");
    let dir = project.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    let v1 = help_in(&dir);
    assert!(v1.contains("cargo run -- migrate\n"), "{v1}");

    fs::write(
        dir.join("0001_initial.json"),
        r#"{"app": "project", "engine": 2, "format": 1, "id": "0001_initial", "operations": []}"#,
    )
    .unwrap();
    let v2 = help_in(&dir);
    assert!(v2.contains("cargo run -- dbmigrate apply\n"), "{v2}");
    assert!(v2.contains("  dbmigrate make"), "{v2}");
    assert!(v2.contains("applied by `dbmigrate apply`"), "{v2}");
    for v1_verb in [
        "makemigrations",
        "migrate ",
        "migrate-registry",
        "migrate-tenants",
        "showmigrations",
        "downgrade",
    ] {
        assert!(
            !v2.lines().any(|l| l.trim_start().starts_with(v1_verb)),
            "engine v2 help lists `{v1_verb}`:\n{v2}"
        );
    }
    assert!(!v2.contains("cargo run -- migrate"), "{v2}");
}

/// `init_tenancy_with` takes `_dir`, touches no filesystem, and returns
/// `Ok(InitTenancyReport::default())`. Help must not advertise
/// "Materialize bootstrap migrations into ./migrations/."
#[cfg(all(feature = "tenancy", feature = "manage"))]
#[test]
fn init_tenancy_help_does_not_promise_files() {
    let h = help();
    assert!(
        h.contains("init-tenancy"),
        "the verb should still be listed — it is kept for compatibility"
    );
    assert!(
        !h.contains("Materialize bootstrap migrations"),
        "init-tenancy writes nothing; help must not say it materializes migrations:\n{h}"
    );
    assert!(
        h.contains("No-op"),
        "help should say plainly that the verb does nothing:\n{h}"
    );
}

/// `create-tenant --server <name>` exists; help must list it.
#[cfg(all(feature = "tenancy", feature = "manage"))]
#[test]
fn create_tenant_help_lists_server() {
    let h = help();
    assert!(h.contains("--server <name>"), "{h}");
}

/// `create-operator` reads `--password-stdin`; help must list it.
#[cfg(all(feature = "tenancy", feature = "manage"))]
#[test]
fn create_operator_help_lists_password_stdin() {
    let h = help();
    let line = h
        .lines()
        .find(|l| l.trim_start().starts_with("create-operator "))
        .expect("create-operator is listed");
    assert!(line.contains("--password-stdin"), "{line}");
}

/// The parser takes two positionals and then **flags only** — a third
/// positional is rejected with "unexpected argument", so help must not
/// advertise `create-user-key <slug> <username> [label]`.
///
/// The MCP block is feature-gated, so this only runs where the line is
/// actually emitted.
#[cfg(all(feature = "tenancy", feature = "manage", feature = "mcp"))]
#[test]
fn create_user_key_help_shows_flags_not_a_third_positional() {
    let h = help();
    let line = h
        .lines()
        .find(|l| l.contains("create-user-key"))
        .unwrap_or_else(|| panic!("create-user-key should be listed:\n{h}"));

    assert!(
        line.contains("--label"),
        "the label is a flag, not a positional: {line}"
    );
    assert!(
        !line.contains("[label]"),
        "`[label]` reads as a third positional, which the parser rejects: {line}"
    );
}

/// A SQLite server takes only a directory; help must show that form
/// and say SQLite tenants need database mode.
#[cfg(all(feature = "tenancy", feature = "manage"))]
#[test]
fn db_server_help_shows_the_sqlite_form() {
    let h = help();
    assert!(
        h.lines().any(
            |l| l.contains("add-db-server <name> --sqlite-dir <absolute dir>")
                && !l.contains("--host")
        ),
        "{h}"
    );
    assert!(
        h.contains("SQLite has no schemas: use --mode database"),
        "{h}"
    );
}

/// The login form lives at the route config's `login_url`; `/__login` is 404.
#[cfg(all(feature = "tenancy", feature = "manage"))]
#[test]
fn create_user_help_names_the_real_login_path() {
    let h = help();
    let login = rustango::tenancy::RouteConfig::default().login_url;
    assert!(!h.contains("/__login"), "{h}");
    assert!(h.contains(&format!("<apex>{login}")), "{h}");
}

/// Each tenant verb's description sits under that verb, not its neighbour.
#[cfg(all(feature = "tenancy", feature = "manage"))]
#[test]
fn tenant_verbs_carry_their_own_description() {
    let h = help();
    let section = h
        .split("TENANT MANAGEMENT:\n")
        .nth(1)
        .and_then(|s| s.split("\n\n").next())
        .unwrap_or_else(|| panic!("no TENANT MANAGEMENT section:\n{h}"));
    // A line indented by exactly two spaces starts a verb's entry.
    let mut entries: Vec<(String, String)> = Vec::new();
    for line in section.lines() {
        match line.strip_prefix("  ") {
            Some(rest) if !rest.starts_with(' ') => {
                let verb = rest.split_whitespace().next().unwrap_or_default();
                entries.push((verb.to_owned(), line.to_owned()));
            }
            _ => match entries.last_mut() {
                Some((_, text)) => text.push_str(line),
                None => panic!("text before the first verb: {line}"),
            },
        }
    }
    for (verb, phrase) in [
        ("create-tenant", "Provision a new tenant"),
        ("create-tenant", "SQLite has no schemas"),
        ("test-tenant-connection", "writes no registry row"),
        ("drop-tenant", "Soft-delete"),
        ("purge-tenant", "HARD-delete"),
        ("edit-tenant", "Change routing"),
        ("reseal-tenant-secrets", "Re-seal stored tenant URLs"),
    ] {
        let owner: Vec<&str> = entries
            .iter()
            .filter(|(_, text)| text.contains(phrase))
            .map(|(v, _)| v.as_str())
            .collect();
        assert_eq!(owner, [verb], "`{phrase}` belongs to {verb}:\n{section}");
    }
}

// A third test tried to assert that every verb in the help text has a
// dispatcher arm. Dropped: the help block mixes verb entries, wrapped
// prose and `cargo run --` examples at the same indent, so a scanner
// flags "cargo", "tenant", "a" and "name" as missing verbs. Making it
// pass needed a growing list of exceptions, which is how a guard starts
// asserting its own workarounds instead of the property. If that
// property is worth holding, the help block has to become data the
// dispatcher and the printer share — not a heuristic over rendered text.
