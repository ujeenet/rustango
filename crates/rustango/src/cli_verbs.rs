//! The built-in `manage` verbs, and the hint for a mistyped one.

/// The verbs a single-database project dispatches: `Cli` and `manage::migrate`.
/// Includes verbs this build's features drop.
pub(crate) const SINGLE_DB_VERBS: &[&str] = &[
    // `Cli` itself.
    "runserver",
    "run-server",
    "dbshell",
    "help",
    "--help",
    "-h",
    // `manage::migrate`.
    "makemigrations",
    "dbmigrate",
    "migrate",
    "downgrade",
    "showmigrations",
    "status",
    "sqlmigrate",
    "forget-pending",
    "startapp",
    "add-data-op",
    "about",
    "check",
    "docs",
    "version",
    "--version",
    "db:dump",
    "db:restore",
    "db:info",
    "dumpdata",
    "loaddata",
    "showurls",
    "showmodels",
    "create-admin",
    "set-admin-active",
    "reset-admin-totp",
    "clear-builtin-grants",
    "create-admin-role",
    "grant-admin-role",
    "revoke-admin-role",
    "list-admin-roles",
    "flush",
    "prune",
    "clear-cache",
    "clearsessions",
    "createcachetable",
    "create-cache-table",
    "createeventstable",
    "sendtestemail",
    "reseal-jobs",
    "inspectdb",
    "reset-password",
    "change-password",
    "audit-cleanup",
    "make:viewset",
    "make:views",
    "make:api_routes",
    "make:serializer",
    "make:form",
    "make:job",
    "make:scheduled",
    "make:worker",
    "make:notification",
    "make:middleware",
    "make:test",
];

/// The single-database verbs that read migration files: each refuses an
/// engine v2 project before it runs.
pub(crate) const ENGINE_V1_VERBS: &[&str] = &[
    "makemigrations",
    "migrate",
    "downgrade",
    "showmigrations",
    "status",
    "sqlmigrate",
    "forget-pending",
    "add-data-op",
];

/// Refuse an engine v2 project for the engine v1 `args` (verb first),
/// naming the `dbmigrate` verb that does what they asked.
///
/// # Errors
/// [`crate::migrate::MigrateError::EngineV2`] or `MixedEngine`.
pub(crate) fn require_v1_for(
    args: &[String],
    dir: &std::path::Path,
) -> Result<(), crate::migrate::MigrateError> {
    use crate::migrate::MigrateError;
    crate::migrate::require_v1_project(dir).map_err(|e| match e {
        MigrateError::EngineV2 { origin, .. } => MigrateError::EngineV2 {
            origin,
            instead: v2_instead(args),
        },
        other => other,
    })
}

/// The `dbmigrate` command for engine v1 `args`, as the refusal prints it.
fn v2_instead(args: &[String]) -> String {
    let dbm = crate::migrate::DBMIGRATE;
    let rest = args.get(1..).unwrap_or_default();
    let has = |f: &str| rest.iter().any(|a| a == f);
    // The first positional, skipping the values of `--tenant` and `--fake`.
    let valued = ["--tenant", "--fake"];
    let target = rest
        .iter()
        .enumerate()
        .find(|(i, a)| !a.starts_with('-') && (*i == 0 || !valued.contains(&rest[i - 1].as_str())))
        .map(|(_, a)| a.as_str());
    match args.first().map_or("", String::as_str) {
        "migrate" | "migrate-tenants" | "migrate-registry" if has("--squash") => {
            format!("`{dbm} squash <app> <from>..<to>`")
        }
        "migrate" | "migrate-tenants" | "migrate-registry" if has("--dry-run") => {
            format!("`{dbm} apply --plan`")
        }
        "migrate" | "migrate-tenants" | "migrate-registry" if has("--fake") => format!(
            "`{dbm} apply`; a table made by hand is taken over with an `adopt_table` op, \
             not `--fake`"
        ),
        "migrate" | "migrate-tenants" | "migrate-registry" => match target {
            Some("zero") => format!(
                "`{dbm} down <N>`, with N at least the number of files `{dbm} status` \
                 lists as applied"
            ),
            Some(id) => format!(
                "`{dbm} down --to {id}` to go back to it, or `{dbm} apply {id}` to go forward"
            ),
            None => format!("`{dbm} apply`"),
        },
        "downgrade" => format!("`{dbm} down`"),
        "showmigrations" | "status" => format!("`{dbm} status`"),
        "makemigrations" => format!("`{dbm} make`"),
        "sqlmigrate" => format!("`{dbm} sql <id>`"),
        _ => format!("`{dbm}`"),
    }
}

/// Tenancy's own verbs of that kind; the others fall through to
/// [`ENGINE_V1_VERBS`]. `init-tenancy` checks inside, for the wizard too.
#[cfg(feature = "tenancy")]
pub(crate) const TENANCY_ENGINE_V1_VERBS: &[&str] = &[
    "migrate",
    "migrate-tenants",
    "migrate-registry",
    "downgrade",
    "forget-pending",
    "showmigrations",
    "status",
];

/// The verbs `tenancy::manage` adds; the rest fall through to [`SINGLE_DB_VERBS`].
#[cfg(any(feature = "tenancy", feature = "manage", test))]
pub(crate) const TENANCY_VERBS: &[&str] = &[
    "create-tenant",
    "test-tenant-connection",
    "drop-tenant",
    "purge-tenant",
    "list-tenants",
    "check-tenants",
    "repair-tenant",
    "edit-tenant",
    "reseal-tenant-secrets",
    "list-hosts",
    "add-host",
    "remove-host",
    "set-host-enabled",
    "add-db-server",
    "edit-db-server",
    "list-db-servers",
    "test-db-server",
    "remove-db-server",
    "prewarm-pools",
    "migrate-tenants",
    "migrate-registry",
    "migrate-tenant-storage",
    "create-operator",
    "list-operators",
    "set-operator-active",
    "reset-operator-totp",
    "list-runs",
    "show-run",
    "audit-log",
    "create-user",
    "create-superuser",
    "set-superuser",
    "revoke-passkey",
    "reset-user-totp",
    "set-password-link",
    "reset-operator-password",
    "change-operator-password",
    "init-tenancy",
    "wizard",
    "init",
    "menu",
    "actions",
    "create-role",
    "adopt-role",
    "list-roles",
    "assign-role",
    "revoke-role",
    "grant-perm",
    "revoke-perm",
    "create-api-key",
    "create-agent",
    "rotate-agent-secret",
    "list-agents",
    "create-skill",
    "grant-skill",
    "revoke-skill",
    "list-skills",
    "create-user-key",
    "list-user-keys",
    "revoke-user-key",
    "map-skill-permission",
    "unmap-skill-permission",
    "seed-permissions",
    "sso-deactivate-idle",
];

/// Spellings from other tools that edit distance cannot reach.
const ALIASES: &[(&str, &str)] = &[("createsuperuser", "create-admin")];

/// `input` with case and the `-` / `_` / `:` separators dropped.
fn squash(input: &str) -> String {
    input
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ':'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Levenshtein distance over chars.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = if ca == *cb {
                prev
            } else {
                1 + prev.min(cur).min(row[j])
            };
            prev = cur;
        }
    }
    row[b.len()]
}

/// The known verb closest to `input`, if one is close enough to be a typo.
pub(crate) fn did_you_mean<'a>(input: &str, verbs: &[&'a [&'a str]]) -> Option<&'a str> {
    let known = || {
        verbs
            .iter()
            .flat_map(|v| v.iter().copied())
            .filter(|v| !v.starts_with('-'))
    };
    let typed = squash(input);
    let limit = (typed.chars().count() / 3).clamp(2, 3);
    let near = known()
        .map(|v| (distance(&typed, &squash(v)), v))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, v)| v);
    near.or_else(|| {
        ALIASES
            .iter()
            .find(|(from, _)| *from == input)
            .and_then(|(_, to)| known().find(|v| v == to))
    })
}

/// The error text for an unknown verb, with a hint when one is near.
pub(crate) fn unknown_verb(input: &str, verbs: &[&[&str]]) -> String {
    match did_you_mean(input, verbs) {
        Some(v) => format!(
            "unknown subcommand: `{input}` — did you mean `{v}`? (run with --help for usage)"
        ),
        None => format!("unknown subcommand: `{input}` (run with --help for usage)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typo_suggests_the_nearest_verb() {
        let single = [SINGLE_DB_VERBS];
        assert_eq!(did_you_mean("migrat", &single), Some("migrate"));
        assert_eq!(
            did_you_mean("showmigration", &single),
            Some("showmigrations")
        );
        assert_eq!(
            did_you_mean("change_password", &single),
            Some("change-password")
        );
        assert_eq!(did_you_mean("frobnicate", &single), None);
    }

    #[test]
    fn createsuperuser_maps_to_each_modes_own_verb() {
        assert_eq!(
            did_you_mean("createsuperuser", &[SINGLE_DB_VERBS]),
            Some("create-admin")
        );
        let tenant = [TENANCY_VERBS, SINGLE_DB_VERBS];
        assert_eq!(
            did_you_mean("createsuperuser", &tenant),
            Some("create-superuser")
        );
    }

    #[test]
    fn the_error_carries_the_hint() {
        let msg = unknown_verb("makemigration", &[SINGLE_DB_VERBS]);
        assert!(msg.contains("did you mean `makemigrations`?"), "{msg}");
        assert!(!unknown_verb("zzzzzz", &[SINGLE_DB_VERBS]).contains("did you mean"));
    }

    #[test]
    fn no_verb_is_in_both_lists() {
        for v in TENANCY_VERBS {
            assert!(!SINGLE_DB_VERBS.contains(v), "{v}");
        }
    }

    /// A tenancy project prints only its own help, and runs these verbs too.
    #[cfg(feature = "tenancy")]
    #[test]
    fn the_tenancy_help_names_every_verb_it_runs() {
        // Another name of a listed verb, or for a single-database admin only.
        const LEFT_OUT: &[&str] = &[
            "runserver",
            "help",
            "--help",
            "-h",
            "status",
            "create-admin",
            "set-admin-active",
            "reset-admin-totp",
            "create-admin-role",
            "grant-admin-role",
            "revoke-admin-role",
            "list-admin-roles",
        ];
        let project = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        crate::tenancy::manage::write_help(&mut out, &project.path().join("migrations")).unwrap();
        let help = String::from_utf8(out).unwrap();
        for verb in SINGLE_DB_VERBS.iter().filter(|v| !LEFT_OUT.contains(v)) {
            let gated = match *verb {
                "clear-cache" | "clearsessions" | "createcachetable" | "create-cache-table" => {
                    cfg!(feature = "cache")
                }
                "createeventstable" => cfg!(feature = "sse"),
                "reseal-jobs" => cfg!(all(feature = "jobs-postgres", feature = "_aead")),
                // Engine v2 only; the project here is on v1.
                "dbmigrate" => false,
                _ => true,
            };
            assert!(!gated || help.contains(verb), "`{verb}` is not in the help");
        }
    }

    /// Each engine v1 form names the `dbmigrate` verb doing the same thing.
    #[test]
    fn v1_forms_name_their_own_v2_verb() {
        let of = |a: &[&str]| v2_instead(&a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert_eq!(of(&["migrate"]), "`manage dbmigrate apply`");
        assert!(of(&["migrate", "--squash"]).starts_with("`manage dbmigrate squash "));
        assert_eq!(
            of(&["migrate", "--dry-run"]),
            "`manage dbmigrate apply --plan`"
        );
        assert!(of(&["migrate", "zero"]).starts_with("`manage dbmigrate down <N>`"));
        let back = of(&["migrate", "0003_x"]);
        assert!(
            back.contains("`manage dbmigrate down --to 0003_x`"),
            "{back}"
        );
        assert_eq!(
            of(&["migrate", "--tenant", "acme"]),
            "`manage dbmigrate apply`"
        );
        assert!(of(&["migrate", "--fake", "0001_a"]).contains("`adopt_table`"));
        assert_eq!(of(&["downgrade"]), "`manage dbmigrate down`");
        assert_eq!(of(&["makemigrations"]), "`manage dbmigrate make`");
    }
}
