//! `manage menu` — numbered choices over the tenancy verbs.
//!
//! There are 42 verbs. Reading `--help` tells you they exist; it does not
//! help you run one you have never run before. The menu lists them by group,
//! asks only for what the verb will not ask for itself, echoes the command it
//! is about to run, and comes back for the next action.
//!
//! ## Why the catalog is small
//!
//! Most verbs already prompt for their own required values on a terminal —
//! `create-tenant` asks for a slug, `create-operator` asks for a username and
//! reads the password without echoing it (`manage_interactive`). Re-asking
//! here would duplicate that and, for passwords, do it worse. So [`Action`]
//! carries only the options a verb will *not* prompt for: `--days`,
//! `--mode`, `--generate`. Everything else is left to the verb.
//!
//! Each pick re-enters [`super::dispatch`], so the menu cannot drift from
//! what the flags do — same code path, different front end.

use std::io::Write;

use crate::manage_interactive::LineSource;
use std::path::Path;

use crate::tenancy::error::TenancyError;
use crate::tenancy::pools::TenantPools;
use crate::tenancy::TenantDb;

use super::wizard::{prompt_value, prompt_yes_no};
use super::InitTenancyFn;

/// An option the menu asks about, appended to the argv when answered.
enum Ask {
    /// `--name <value>`; skipped when the answer is empty.
    Value {
        flag: &'static str,
        label: &'static str,
        default: Option<&'static str>,
    },
    /// `--name`; appended only when the answer is yes.
    Toggle {
        flag: &'static str,
        question: &'static str,
    },
    /// One of two flags, always appended — for a verb that refuses to guess
    /// a direction, where "no answer" is not a valid argv.
    Either {
        question: &'static str,
        yes: &'static str,
        no: &'static str,
    },
}

struct Action {
    verb: &'static str,
    about: &'static str,
    asks: &'static [Ask],
}

struct Group {
    title: &'static str,
    actions: &'static [Action],
}

const GROUPS: &[Group] = &[
    Group {
        title: "TENANTS",
        actions: &[
            Action {
                verb: "list-tenants",
                about: "every tenant in the registry",
                asks: &[],
            },
            Action {
                verb: "create-tenant",
                about: "provision a new tenant",
                // No schema default: MySQL and SQLite registries cannot use it.
                asks: &[
                    Ask::Value {
                        flag: "--server",
                        label: "saved database server to create the database on (blank for none)",
                        default: None,
                    },
                    Ask::Value {
                        flag: "--database-url",
                        label: "or an existing database URL (blank for none)",
                        default: None,
                    },
                    Ask::Value {
                        flag: "--mode",
                        label: "storage mode (schema|database; blank: database if either is given)",
                        default: None,
                    },
                    Ask::Value {
                        flag: "--display-name",
                        label: "display name (blank to skip)",
                        default: None,
                    },
                    Ask::Value {
                        flag: "--host-pattern",
                        label: "host pattern (blank to skip)",
                        default: None,
                    },
                ],
            },
            Action {
                verb: "edit-tenant",
                about: "change routing and display config",
                asks: &[
                    Ask::Value {
                        flag: "--display-name",
                        label: "display name (blank to leave alone)",
                        default: None,
                    },
                    Ask::Value {
                        flag: "--host-pattern",
                        label: "host pattern (blank to leave alone)",
                        default: None,
                    },
                ],
            },
            Action {
                verb: "drop-tenant",
                about: "soft-delete a tenant; data preserved",
                asks: &[],
            },
            Action {
                verb: "purge-tenant",
                about: "HARD-delete a tenant and its schema",
                asks: &[Ask::Toggle {
                    flag: "--purge-database",
                    question: "also drop the tenant's database?",
                }],
            },
            Action {
                verb: "test-tenant-connection",
                about: "check a database URL before using it",
                asks: &[],
            },
        ],
    },
    Group {
        title: "INSPECTION",
        actions: &[
            Action {
                verb: "list-runs",
                about: "recent provisioning and migration runs",
                asks: &[Ask::Value {
                    flag: "--kind",
                    label: "kind (provision|migrate, blank for both)",
                    default: None,
                }],
            },
            Action {
                verb: "show-run",
                about: "one run's steps, from the recorded events",
                asks: &[],
            },
            Action {
                verb: "audit-log",
                about: "who changed what in the registry, and when",
                asks: &[Ask::Value {
                    flag: "--table",
                    label: "table (blank for all)",
                    default: None,
                }],
            },
        ],
    },
    Group {
        title: "HOSTNAMES",
        actions: &[
            Action {
                verb: "list-hosts",
                about: "every hostname a tenant answers on",
                asks: &[],
            },
            Action {
                verb: "add-host",
                about: "bind an extra hostname to a tenant",
                asks: &[],
            },
            Action {
                verb: "remove-host",
                about: "unbind one",
                asks: &[],
            },
            Action {
                verb: "set-host-enabled",
                about: "park or serve a bound hostname",
                asks: &[Ask::Either {
                    question: "serve it? (no parks it)",
                    yes: "--on",
                    no: "--off",
                }],
            },
        ],
    },
    Group {
        title: "DATABASE SERVERS",
        actions: &[
            Action {
                verb: "list-db-servers",
                about: "saved database servers, without secrets",
                asks: &[],
            },
            Action {
                verb: "add-db-server",
                about: "save a server's admin login (password asked hidden)",
                asks: &[
                    Ask::Value {
                        flag: "--host",
                        label: "host (blank on SQLite)",
                        default: None,
                    },
                    Ask::Value {
                        flag: "--port",
                        label: "port (blank for the default)",
                        default: None,
                    },
                    Ask::Value {
                        flag: "--user",
                        label: "admin user (blank on SQLite)",
                        default: None,
                    },
                    Ask::Value {
                        flag: "--sqlite-dir",
                        label: "SQLite directory (blank on a server)",
                        default: None,
                    },
                ],
            },
            Action {
                verb: "test-db-server",
                about: "log in and report the admin login's rights",
                asks: &[],
            },
            Action {
                verb: "edit-db-server",
                about: "change a saved server",
                asks: &[
                    Ask::Value {
                        flag: "--host",
                        label: "new host (blank keeps it)",
                        default: None,
                    },
                    Ask::Value {
                        flag: "--port",
                        label: "new port (blank keeps it)",
                        default: None,
                    },
                    Ask::Toggle {
                        flag: "--prompt-password",
                        question: "change the password?",
                    },
                ],
            },
            Action {
                verb: "remove-db-server",
                about: "delete a saved server no tenant uses",
                asks: &[],
            },
        ],
    },
    Group {
        title: "OPERATORS AND USERS",
        actions: &[
            Action {
                verb: "list-operators",
                about: "every operator and whether they are active",
                asks: &[],
            },
            Action {
                verb: "create-operator",
                about: "an apex-level account for the operator console",
                asks: &[Ask::Toggle {
                    flag: "--generate",
                    question: "generate a password instead of choosing one?",
                }],
            },
            Action {
                verb: "set-operator-active",
                about: "turn an operator's access off or back on",
                asks: &[Ask::Either {
                    question: "activate them? (no deactivates)",
                    yes: "--on",
                    no: "--off",
                }],
            },
            Action {
                verb: "reset-operator-password",
                about: "reset an operator's password",
                asks: &[Ask::Toggle {
                    flag: "--generate",
                    question: "generate the new password?",
                }],
            },
            Action {
                verb: "create-user",
                about: "a tenant-scoped user",
                asks: &[
                    Ask::Toggle {
                        flag: "--superuser",
                        question: "make them a superuser?",
                    },
                    Ask::Toggle {
                        flag: "--generate",
                        question: "generate a password instead of choosing one?",
                    },
                ],
            },
            Action {
                verb: "set-superuser",
                about: "promote or demote a tenant user",
                asks: &[Ask::Toggle {
                    flag: "--off",
                    question: "demote instead of promote?",
                }],
            },
            Action {
                verb: "reset-password",
                about: "reset a tenant user's password",
                asks: &[Ask::Toggle {
                    flag: "--generate",
                    question: "generate the new password?",
                }],
            },
        ],
    },
    Group {
        title: "ROLES AND PERMISSIONS",
        actions: &[
            Action {
                verb: "list-roles",
                about: "roles defined for a tenant",
                asks: &[],
            },
            Action {
                verb: "create-role",
                about: "define a new role",
                asks: &[],
            },
            Action {
                verb: "adopt-role",
                about: "let seeds and SSO use a role by name",
                asks: &[],
            },
            Action {
                verb: "assign-role",
                about: "give a user a role",
                asks: &[],
            },
            Action {
                verb: "revoke-role",
                about: "take a role away",
                asks: &[],
            },
            Action {
                verb: "seed-permissions",
                about: "create the built-in permission rows",
                asks: &[],
            },
        ],
    },
    Group {
        title: "MIGRATIONS AND MAINTENANCE",
        actions: &[
            Action {
                verb: "migrate",
                about: "apply migrations: registry first, then every tenant",
                asks: &[],
            },
            Action {
                verb: "migrate-registry",
                about: "the registry database only",
                asks: &[],
            },
            Action {
                verb: "migrate-tenants",
                about: "every active tenant",
                asks: &[],
            },
            Action {
                verb: "dbmigrate apply",
                about: "apply migrations: the registry chain, then every tenant's",
                asks: &[],
            },
            Action {
                verb: "dbmigrate status",
                about: "applied and pending migrations, per database",
                asks: &[],
            },
            Action {
                verb: "audit-cleanup",
                about: "trim old audit-log entries",
                asks: &[Ask::Value {
                    flag: "--days",
                    label: "delete entries older than (days)",
                    default: Some("90"),
                }],
            },
            Action {
                verb: "prewarm-pools",
                about: "open a connection per tenant up front",
                asks: &[],
            },
            Action {
                verb: "wizard",
                about: "guided first-time setup",
                asks: &[],
            },
        ],
    },
];

/// Loop: show the menu, run one verb, come back. Ends on `q` or EOF.
pub(super) async fn menu_cmd<R: LineSource + ?Sized, W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    init_fn: InitTenancyFn,
    reader: &mut R,
    writer: &mut W,
) -> Result<(), TenancyError> {
    let v2 = crate::migrate::ProjectEngine::is_v2_project(dir);
    let flat = flatten(v2);
    loop {
        write_menu(writer, &flat, v2)?;
        let Some(action) = pick(reader, writer, &flat, dir)? else {
            writeln!(writer)?;
            return Ok(());
        };

        let argv = build_argv(action, reader, writer)?;
        writeln!(writer)?;
        writeln!(writer, "  Same thing without the menu:")?;
        // A typed database URL may hold a password.
        let shown: Vec<String> = argv
            .iter()
            .map(|a| crate::sql::connect_diagnosis::redact(a))
            .collect();
        writeln!(writer, "    cargo run -- {}", shown.join(" "))?;
        writeln!(writer)?;

        // Same match the flags go through — boxed because this is the one
        // place dispatch is re-entered from inside itself.
        let outcome = Box::pin(super::dispatch(
            pools,
            registry_url,
            dir,
            argv,
            writer,
            init_fn,
        ))
        .await;

        // A failed verb ends that action, not the session: the operator is
        // sitting right there and the usual answer is to pick again.
        if let Err(e) = outcome {
            writeln!(writer, "  {} failed: {e}", action.verb)?;
        }

        if !prompt_yes_no(reader, writer, "\n  Another action?", true)? {
            return Ok(());
        }
    }
}

/// Every action offered in menu order, so a typed number maps to one entry.
fn flatten(v2: bool) -> Vec<&'static Action> {
    GROUPS
        .iter()
        .flat_map(|g| g.actions.iter())
        .filter(|a| a.offered(v2))
        .collect()
}

impl Action {
    /// The first word, the verb `dispatch` matches.
    fn command(&self) -> &'static str {
        self.verb.split(' ').next().unwrap_or(self.verb)
    }

    /// Whether a project on engine v2 (`v2`) or v1 can run it: the engine v1
    /// verbs refuse a v2 project, `dbmigrate` a v1 one.
    fn offered(&self, v2: bool) -> bool {
        if v2 {
            !crate::cli_verbs::TENANCY_ENGINE_V1_VERBS.contains(&self.command())
        } else {
            self.command() != "dbmigrate"
        }
    }
}

fn write_menu<W: Write>(w: &mut W, flat: &[&Action], v2: bool) -> Result<(), TenancyError> {
    let width = flat.iter().map(|a| a.verb.len()).max().unwrap_or(0);
    let iw = flat.len().to_string().len();
    writeln!(w)?;
    writeln!(w, "  rustango manage — pick an action")?;
    let mut n = 0;
    for group in GROUPS {
        writeln!(w)?;
        writeln!(w, "  {}", group.title)?;
        for action in group.actions.iter().filter(|a| a.offered(v2)) {
            n += 1;
            writeln!(w, "    {n:>iw$}) {:<width$}  {}", action.verb, action.about)?;
        }
    }
    writeln!(w)?;
    writeln!(w, "    {:>iw$}  quit", "q")?;
    writeln!(w, "    {:>iw$}  every other verb: cargo run -- --help", "?")?;
    Ok(())
}

/// Read a choice. `None` means quit (typed `q`, or EOF).
fn pick<'a, R: LineSource + ?Sized, W: Write>(
    reader: &mut R,
    writer: &mut W,
    flat: &[&'a Action],
    dir: &Path,
) -> Result<Option<&'a Action>, TenancyError> {
    loop {
        write!(writer, "\n  > ")?;
        writer.flush()?;
        let mut buf = String::new();
        if reader.read_line_from(&mut buf)? == 0 {
            return Ok(None); // EOF — piped input ran out.
        }
        let raw = buf.trim();
        match raw {
            "q" | "quit" | "exit" => return Ok(None),
            "?" | "help" => {
                super::write_help(writer, dir)?;
                continue;
            }
            "" => continue,
            _ => {}
        }
        if let Ok(n) = raw.parse::<usize>() {
            if n >= 1 && n <= flat.len() {
                return Ok(Some(flat[n - 1]));
            }
        }
        // Typing the verb works too — it is on screen right above.
        if let Some(a) = flat.iter().find(|a| a.verb == raw) {
            return Ok(Some(a));
        }
        writeln!(writer, "  pick 1-{}, or q to quit", flat.len())?;
    }
}

/// The argv for `action`, asking only what the verb will not ask itself.
fn build_argv<R: LineSource + ?Sized, W: Write>(
    action: &Action,
    reader: &mut R,
    writer: &mut W,
) -> Result<Vec<String>, TenancyError> {
    let mut argv: Vec<String> = action.verb.split(' ').map(str::to_owned).collect();
    if !action.asks.is_empty() {
        writeln!(writer)?;
    }
    for ask in action.asks {
        match ask {
            Ask::Value {
                flag,
                label,
                default,
            } => {
                let v = prompt_value(reader, writer, &format!("  {label}"), *default)?;
                // The parser takes such a value only after `=`.
                if v.starts_with("--") {
                    argv.push(format!("{flag}={v}"));
                } else if !v.is_empty() {
                    argv.push((*flag).to_owned());
                    argv.push(v);
                }
            }
            Ask::Toggle { flag, question } => {
                if prompt_yes_no(reader, writer, &format!("  {question}"), false)? {
                    argv.push((*flag).to_owned());
                }
            }
            Ask::Either { question, yes, no } => {
                let pick = prompt_yes_no(reader, writer, &format!("  {question}"), true)?;
                argv.push((*if pick { yes } else { no }).to_owned());
            }
        }
    }
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn the_db_server_verbs_are_offered() {
        let verbs: Vec<&str> = flatten(false).iter().map(|a| a.verb).collect();
        for v in [
            "add-db-server",
            "list-db-servers",
            "test-db-server",
            "edit-db-server",
            "remove-db-server",
        ] {
            assert!(verbs.contains(&v), "{v}");
        }
    }

    /// Every menu entry must be a verb the dispatcher handles.
    ///
    /// The catalog is a second list of verb names, so it can rot: rename a
    /// verb and the menu keeps offering the old spelling, which falls
    /// through to the single-tenant runner and fails with something
    /// unrelated. Reading the match arms is crude but it is the only way to
    /// compare against the real table without running a database.
    #[test]
    fn every_menu_verb_is_dispatchable() {
        let src = include_str!("mod.rs");
        for action in flatten(false).into_iter().chain(flatten(true)) {
            let arm = format!("\"{}\"", action.command());
            assert!(
                src.contains(&arm),
                "the menu offers `{}`, which no arm of `dispatch` matches — \
                 it would fall through to the single-tenant runner",
                action.verb
            );
        }
    }

    /// A verb listed twice would make one of the two numbers unreachable.
    #[test]
    fn no_verb_appears_twice() {
        let mut seen: Vec<&str> = Vec::new();
        for action in GROUPS.iter().flat_map(|g| g.actions.iter()) {
            assert!(
                !seen.contains(&action.verb),
                "`{}` is in the menu twice",
                action.verb
            );
            seen.push(action.verb);
        }
    }

    /// Numbering is positional, so the flat order must match what is printed.
    #[test]
    fn numbering_matches_the_printed_order() {
        for v2 in [false, true] {
            let flat = flatten(v2);
            let mut out = Vec::new();
            write_menu(&mut out, &flat, v2).expect("render");
            let text = String::from_utf8(out).expect("utf8");
            for (i, action) in flat.iter().enumerate() {
                assert!(
                    text.contains(&format!("{}) {}", i + 1, action.verb)),
                    "entry {} should be `{}`:\n{text}",
                    i + 1,
                    action.verb
                );
            }
        }
    }

    #[test]
    fn a_number_and_the_verb_itself_pick_the_same_action() {
        let flat = flatten(false);
        for (i, action) in flat.iter().enumerate() {
            let by_number = format!("{}\n", i + 1);
            let mut sink = Vec::new();
            let picked = pick(&mut Cursor::new(by_number), &mut sink, &flat, Path::new(""))
                .expect("pick")
                .expect("some");
            assert_eq!(picked.verb, action.verb);

            let mut sink = Vec::new();
            let by_name = pick(
                &mut Cursor::new(format!("{}\n", action.verb)),
                &mut sink,
                &flat,
                Path::new(""),
            )
            .expect("pick")
            .expect("some");
            assert_eq!(by_name.verb, action.verb);
        }
    }

    #[test]
    fn quit_and_eof_both_end_the_menu() {
        let flat = flatten(false);
        for input in ["q\n", "quit\n", ""] {
            let mut sink = Vec::new();
            let got = pick(&mut Cursor::new(input), &mut sink, &flat, Path::new("")).expect("pick");
            assert!(got.is_none(), "`{input:?}` should end the menu");
        }
    }

    /// An out-of-range number re-asks rather than running something else.
    #[test]
    fn a_bad_choice_reprompts() {
        let flat = flatten(false);
        let input = format!("{}\n2\n", flat.len() + 1);
        let mut sink = Vec::new();
        let picked = pick(&mut Cursor::new(input), &mut sink, &flat, Path::new(""))
            .expect("pick")
            .expect("some");
        assert_eq!(picked.verb, flat[1].verb);
        let text = String::from_utf8(sink).expect("utf8");
        assert!(text.contains("pick 1-"), "should have complained: {text}");
    }

    /// A pick must actually reach the verb — the whole point of re-entering
    /// `dispatch` rather than describing what the verb would have done.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn picking_an_action_runs_it() {
        use crate::sql::sqlx;

        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let pool = crate::sql::SqlitePool::connect(&url)
            .await
            .expect("connect");
        let pools = TenantPools::<sqlx::Sqlite>::new(pool);
        let migrations = tempfile::tempdir().expect("migrations");

        let mut buf: Vec<u8> = Vec::new();
        super::super::run_with_writer(
            &pools,
            &url,
            migrations.path(),
            vec!["migrate-registry".to_owned()],
            &mut buf,
        )
        .await
        .expect("migrate-registry");

        // Pick `list-tenants` by name, then decline another action.
        let mut out: Vec<u8> = Vec::new();
        menu_cmd(
            &pools,
            &url,
            migrations.path(),
            crate::tenancy::bootstrap::init_tenancy,
            &mut Cursor::new("list-tenants\nn\n"),
            &mut out,
        )
        .await
        .expect("menu");

        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("cargo run -- list-tenants"),
            "the menu should echo the command it runs:\n{text}"
        );
        // `list-tenants` on an empty registry still prints its own header, so
        // reaching the verb is observable without seeding anything.
        assert!(
            !text.contains("list-tenants failed"),
            "the verb should have run cleanly:\n{text}"
        );
    }

    /// An engine v2 project is offered `dbmigrate`, not the engine v1 verbs
    /// that refuse it; an engine v1 project the other way round.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn the_menu_offers_the_project_engine_verbs() {
        use crate::sql::sqlx;
        let pool = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let pools = TenantPools::<sqlx::Sqlite>::new(pool);
        let project = tempfile::tempdir().expect("tempdir");
        let dir = project.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let menu = |dir: std::path::PathBuf| {
            let pools = &pools;
            async move {
                let mut out: Vec<u8> = Vec::new();
                menu_cmd(
                    pools,
                    "sqlite::memory:",
                    &dir,
                    crate::tenancy::bootstrap::init_tenancy,
                    &mut Cursor::new("q\n"),
                    &mut out,
                )
                .await
                .expect("menu");
                String::from_utf8(out).expect("utf8")
            }
        };
        let offers = |text: &str, verb: &str| text.contains(&format!(") {verb} "));
        let v1 = menu(dir.clone()).await;
        assert!(
            offers(&v1, "migrate") && !offers(&v1, "dbmigrate apply"),
            "{v1}"
        );

        std::fs::write(
            dir.join("0001_initial.json"),
            r#"{"app": "project", "engine": 2, "format": 1, "id": "0001_initial", "operations": []}"#,
        )
        .unwrap();
        let v2 = menu(dir).await;
        assert!(offers(&v2, "dbmigrate apply"), "{v2}");
        for verb in ["migrate", "migrate-registry", "migrate-tenants"] {
            assert!(!offers(&v2, verb), "engine v2 menu offers `{verb}`:\n{v2}");
        }
    }

    /// Whatever the menu writes, the verb takes it and asks for the rest: no
    /// pick may end in a usage error, with every option answered or none.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn every_menu_pick_asks_for_what_is_missing() {
        use crate::manage_interactive::script;
        use crate::sql::sqlx;
        // A server needs a host and user or a directory, so none answered is
        // refused; the rest read no terminal or start the menu's own loops.
        const OTHER: &[&str] = &["add-db-server", "edit-db-server", "edit-tenant", "wizard"];
        const NO_WORDS: &[&str] = &[
            "list-tenants",
            "list-runs",
            "audit-log",
            "list-db-servers",
            "list-operators",
            "seed-permissions",
            "audit-cleanup",
            "prewarm-pools",
            "migrate",
            "migrate-registry",
            "migrate-tenants",
        ];
        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let pool = crate::sql::SqlitePool::connect(&url)
            .await
            .expect("connect");
        let pools = TenantPools::<sqlx::Sqlite>::new(pool);
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let init = crate::tenancy::bootstrap::init_tenancy;
        super::super::run_with_writer(
            &pools,
            &url,
            &dir,
            vec!["migrate-registry".to_owned()],
            &mut Vec::new(),
        )
        .await
        .expect("migrate-registry");

        for action in flatten(false) {
            if OTHER.contains(&action.verb) {
                continue;
            }
            for answer in ["\n", "y\n"] {
                let answers = answer.repeat(action.asks.len());
                let argv =
                    build_argv(action, &mut Cursor::new(answers), &mut Vec::new()).expect("argv");
                // A number is a slug, a name and a run id.
                script::answer(&["1", "1", "1", "1"]);
                let shown = argv.join(" ");
                let done = Box::pin(super::super::dispatch(
                    &pools,
                    &url,
                    &dir,
                    argv,
                    &mut Vec::new(),
                    init,
                ))
                .await;
                // `y` is no storage mode, kind or number of days.
                let refused_value = matches!(&done, Err(TenancyError::Usage(e))
                    if answer != "\n" && e.to_string().contains("`y`"));
                assert!(
                    refused_value || !matches!(done, Err(TenancyError::Usage(_))),
                    "`{shown}`: {done:?}"
                );
                if !refused_value && !NO_WORDS.contains(&action.verb) {
                    assert!(!script::asked().is_empty(), "`{shown}` asked nothing");
                }
            }
        }
    }

    /// Control must come back from a verb that reached for stdin itself —
    /// the menu must not deadlock there.
    ///
    /// A `Cursor` cannot drive the verb's *own* prompt: `manage_interactive`
    /// reads the process's stdin, which under `cargo test` is not a
    /// terminal, so the verb gets `None` and errors. That is still the
    /// assertion worth making here — the verb ran, reached for input,
    /// returned, and the loop moved on to the next question. Under the old
    /// held-`StdinLock` design that hung, and nothing after the first
    /// prompt was ever written.
    ///
    /// The full nested-prompt path needs a real terminal; see the pty
    /// check in the issue.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_verb_that_prompts_for_itself_completes() {
        use crate::sql::sqlx;

        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let pool = crate::sql::SqlitePool::connect(&url)
            .await
            .expect("connect");
        let pools = TenantPools::<sqlx::Sqlite>::new(pool);
        let migrations = tempfile::tempdir().expect("migrations");

        let mut buf: Vec<u8> = Vec::new();
        super::super::run_with_writer(
            &pools,
            &url,
            migrations.path(),
            vec!["migrate-registry".to_owned()],
            &mut buf,
        )
        .await
        .expect("migrate-registry");

        // Pick drop-tenant — which prompts for a slug — then decline
        // another action. The `n` must still be consumed by the menu,
        // proving the loop got control back.
        let mut out: Vec<u8> = Vec::new();
        menu_cmd(
            &pools,
            &url,
            migrations.path(),
            crate::tenancy::bootstrap::init_tenancy,
            &mut Cursor::new("drop-tenant\nn\n"),
            &mut out,
        )
        .await
        .expect("menu");

        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("drop-tenant failed"),
            "the verb should have run and reported:\n{text}"
        );
        assert!(
            text.contains("Another action?"),
            "the loop must reach the next question rather than hang:\n{text}"
        );
    }

    /// Declining "another action?" ends the loop rather than re-showing the
    /// menu forever — a menu that cannot be left is worse than no menu.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn the_loop_ends_when_asked() {
        use crate::sql::sqlx;

        let tmp = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let pool = crate::sql::SqlitePool::connect(&url)
            .await
            .expect("connect");
        let pools = TenantPools::<sqlx::Sqlite>::new(pool);
        let migrations = tempfile::tempdir().expect("migrations");

        let mut out: Vec<u8> = Vec::new();
        // `q` at the first prompt: no verb runs at all.
        menu_cmd(
            &pools,
            &url,
            migrations.path(),
            crate::tenancy::bootstrap::init_tenancy,
            &mut Cursor::new("q\n"),
            &mut out,
        )
        .await
        .expect("menu");
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            !text.contains("Same thing without the menu"),
            "quitting should not have run anything:\n{text}"
        );
    }

    /// The menu's create-tenant offers a saved server and never picks
    /// schema mode for a MySQL or SQLite registry.
    #[test]
    fn create_tenant_asks_for_a_server_and_defaults_no_mode() {
        let action = GROUPS
            .iter()
            .flat_map(|g| g.actions)
            .find(|a| a.verb == "create-tenant")
            .expect("in the menu");
        let mut sink = Vec::new();
        let input = "main\n".to_owned() + &"\n".repeat(action.asks.len());
        let argv = build_argv(action, &mut Cursor::new(input), &mut sink).expect("argv");
        assert_eq!(argv, vec!["create-tenant", "--server", "main"]);
    }

    /// The parser refuses `--flag --value`, so the menu writes it with `=`.
    #[test]
    fn an_answer_that_looks_like_a_flag_stays_a_value() {
        let action = GROUPS
            .iter()
            .flat_map(|g| g.actions)
            .find(|a| a.verb == "edit-tenant")
            .expect("in the menu");
        let mut input = Cursor::new("--odd--\n\n");
        let argv = build_argv(action, &mut input, &mut Vec::new()).expect("argv");
        assert_eq!(argv, vec!["edit-tenant", "--display-name=--odd--"]);
    }

    /// Values become `--flag value`; an empty answer drops the flag entirely
    /// so the verb sees its own default rather than an empty string.
    #[test]
    fn answers_become_flags_and_blanks_are_dropped() {
        let action = Action {
            verb: "create-tenant",
            about: "",
            asks: &[
                Ask::Value {
                    flag: "--mode",
                    label: "mode",
                    default: Some("schema"),
                },
                Ask::Value {
                    flag: "--display-name",
                    label: "display name",
                    default: None,
                },
                Ask::Toggle {
                    flag: "--no-migrate",
                    question: "skip migrations?",
                },
            ],
        };
        // mode: enter (default) · display-name: blank · toggle: no
        let mut sink = Vec::new();
        let argv = build_argv(&action, &mut Cursor::new("\n\nn\n"), &mut sink).expect("argv");
        assert_eq!(argv, vec!["create-tenant", "--mode", "schema"]);

        // mode: database · display-name: Acme · toggle: yes
        let mut sink = Vec::new();
        let argv =
            build_argv(&action, &mut Cursor::new("database\nAcme\ny\n"), &mut sink).expect("argv");
        assert_eq!(
            argv,
            vec![
                "create-tenant",
                "--mode",
                "database",
                "--display-name",
                "Acme",
                "--no-migrate"
            ]
        );
    }
}
