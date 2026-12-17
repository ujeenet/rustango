//! Every permission check reads grants through the one reader
//! (`auth::grants::Effective::read`), so an app's grant source answers for
//! all of them. A direct query on a framework grant table outside the files
//! below would read only the framework tables and skip the source.
//!
//! Each entry says why that file may touch the tables; an entry that no
//! longer matches anything fails too, so the list cannot rot.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[path = "support/test_mods.rs"]
mod test_mods;
use test_mods::without_test_mods;

/// What a direct grant-table read looks like in source. The role readers
/// list framework roles, which grant nothing under a replacing source.
const PATTERNS: &[&str] = &[
    "UserRole::objects",
    "RolePermission::objects",
    "UserPermission::objects",
    "\"rustango_user_roles\"",
    "\"rustango_role_permissions\"",
    "\"rustango_user_permissions\"",
    "permissions::user_roles(",
    "user_roles_qs(",
];

/// `(file under crates/, the patterns it may use, why)`.
const ALLOWED: &[(&str, &[&str], &str)] = &[
    (
        "rustango/src/auth/permissions.rs",
        &[
            "UserRole::objects",
            "RolePermission::objects",
            "UserPermission::objects",
            "\"rustango_user_roles\"",
            "\"rustango_role_permissions\"",
            "\"rustango_user_permissions\"",
            "user_roles_qs(",
        ],
        "the models, writers, role readers and the anti-escalation check",
    ),
    (
        "rustango/src/auth/sso/policy/signup.rs",
        &["UserRole::objects", "\"rustango_user_roles\""],
        "SSO role sync writes memberships, refused under a replacing source",
    ),
    (
        "rustango/src/tenancy/member_auth.rs",
        &["UserRole::objects"],
        "a framework role probe, skipped under a replacing source",
    ),
    (
        "rustango/src/tenancy/manage/roles.rs",
        &["RolePermission::objects"],
        "`manage roles` lists framework roles and their codenames",
    ),
    (
        "rustango/src/migrate/v2/system_gen.rs",
        &[
            "\"rustango_user_roles\"",
            "\"rustango_role_permissions\"",
            "\"rustango_user_permissions\"",
        ],
        "maps framework tables to their system migration app",
    ),
    (
        "rustango/src/tenancy/admin.rs",
        &["permissions::user_roles("],
        "landing rules by role; none under a replacing source",
    ),
    (
        "rustango/src/admin/views.rs",
        &["user_roles_qs("],
        "the user panel lists roles; none under a replacing source",
    ),
];

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `file under crates/` → the patterns it uses, test modules and test files left out.
fn uses() -> BTreeMap<String, Vec<&'static str>> {
    let root = crates_dir();
    let mut files = Vec::new();
    for krate in std::fs::read_dir(&root).expect("crates") {
        let src = krate.expect("crate").path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    let mut out = BTreeMap::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with("_tests.rs") || rel.ends_with("/tests.rs") {
            continue;
        }
        let code = without_test_mods(std::fs::read_to_string(&path).expect("read"));
        let hits: Vec<&str> = PATTERNS
            .iter()
            .copied()
            .filter(|p| names(&code, p))
            .collect();
        if !hits.is_empty() {
            out.insert(rel, hits);
        }
    }
    out
}

/// Whether `code` uses `pattern` as a whole name: `AdminUserRole::objects` is not `UserRole::objects`.
fn names(code: &str, pattern: &str) -> bool {
    code.match_indices(pattern).any(|(at, _)| {
        !code[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

#[test]
fn no_grant_table_is_read_around_the_one_reader() {
    let uses = uses();
    let allowed = |f: &str, p: &str| ALLOWED.iter().any(|(a, ps, _)| *a == f && ps.contains(&p));
    let stray: Vec<_> = uses
        .iter()
        .flat_map(|(f, ps)| ps.iter().map(move |p| (f.as_str(), *p)))
        .filter(|(f, p)| !allowed(f, p))
        .collect();
    assert!(
        stray.is_empty(),
        "read grants through `has_perm` / `user_permissions` / `CallerPerms`, \
         or add the file and pattern to ALLOWED with a reason: {stray:?}"
    );
    let stale: Vec<_> = ALLOWED
        .iter()
        .flat_map(|(a, ps, _)| ps.iter().map(move |p| (*a, *p)))
        .filter(|(a, p)| !uses.get(*a).is_some_and(|got| got.contains(p)))
        .collect();
    assert!(
        stale.is_empty(),
        "ALLOWED entries that match nothing: {stale:?}"
    );
}
