//! Every built-in verb: an unknown flag exits 65, `--help` exits 0.

use super::exit::class;
use super::{Cli, CommandError};
use crate::cli_verbs::SINGLE_DB_VERBS;
use crate::migrate::MigrateExit;
use crate::sql::Pool;

/// `Cli` handles these before any dispatcher; the rest are help itself.
const CLI_VERBS: &[&str] = &["run-server", "runserver", "run-workers", "dbshell"];
const HELP_VERBS: &[&str] = &["help", "--help", "-h"];

fn argv(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

/// The verbs whose outcome is wrong; one this build lacks is in `missing`.
#[derive(Default)]
struct Report {
    wrong: Vec<String>,
    missing: Vec<String>,
}

impl Report {
    fn check(&mut self, verb: &str, arg: &str, done: Result<(), CommandError>) {
        let want = if arg == "--help" {
            MigrateExit::Done
        } else {
            MigrateExit::Refused
        };
        let text = done.as_ref().err().map(ToString::to_string);
        let text = text.unwrap_or_default();
        if text.contains("unknown subcommand") || text.contains("` feature") {
            self.missing.push(verb.to_owned());
            return;
        }
        let got = match &done {
            Ok(()) => MigrateExit::Done,
            Err(e) => class(&**e),
        };
        if got != want || text.contains("tenancy validation") {
            self.wrong.push(format!("{verb} {arg}: {got:?} {text}"));
        }
    }

    fn assert_clean(&self) {
        assert!(self.wrong.is_empty(), "{:#?}", self.wrong);
        // CI runs one row with every feature on; no verb may hide there.
        if cfg!(all(
            feature = "admin-staff",
            feature = "cache",
            feature = "jobs-postgres",
            feature = "_aead",
            feature = "mcp",
            feature = "passkey",
            feature = "postgres",
            feature = "sse",
            feature = "sso",
            feature = "totp"
        )) {
            assert!(self.missing.is_empty(), "not run: {:?}", self.missing);
        }
    }
}

#[tokio::test]
async fn every_single_database_verb_agrees_on_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let mut report = Report::default();
    for verb in SINGLE_DB_VERBS {
        if CLI_VERBS.contains(verb) || HELP_VERBS.contains(verb) {
            continue;
        }
        for arg in ["--no-such-flag", "--help"] {
            let args = argv(&[verb, arg]);
            let mut out = Vec::new();
            let done = match super::migrate::run_pool_free(&args, &dir, &mut out) {
                Some(done) => done,
                None => super::migrate::run_with_writer(&pool, &dir, args, &mut out).await,
            };
            report.check(verb, arg, done.map_err(Into::into));
        }
    }
    report.assert_clean();
}

#[cfg(feature = "tenancy")]
#[tokio::test]
async fn every_tenancy_verb_agrees_on_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pools = crate::tenancy::TenantPools::new(Pool::connect_sqlite(&url).await.unwrap());
    let mut report = Report::default();
    for verb in crate::cli_verbs::TENANCY_VERBS
        .iter()
        .chain(SINGLE_DB_VERBS)
    {
        if CLI_VERBS.contains(verb) || HELP_VERBS.contains(verb) {
            continue;
        }
        for arg in ["--no-such-flag", "--help"] {
            let mut out = Vec::new();
            let run = crate::tenancy::manage::run_with_writer(
                &pools,
                &url,
                &dir,
                argv(&[verb, arg]),
                &mut out,
            );
            let done = Box::pin(run).await;
            report.check(verb, arg, done.map_err(Into::into));
        }
    }
    report.assert_clean();
}

/// Refused before any database opens, in both modes.
#[tokio::test]
async fn the_verbs_cli_runs_itself_agree_on_usage() {
    let mut modes: Vec<fn() -> Cli> = vec![Cli::new];
    if cfg!(feature = "tenancy") {
        modes.push(|| Cli::new().tenancy());
    }
    for cli in modes {
        for verb in CLI_VERBS {
            cli().run_with_args(argv(&[verb, "--help"])).await.unwrap();
            let e = cli()
                .run_with_args(argv(&[verb, "--no-such-flag"]))
                .await
                .expect_err(verb);
            assert_eq!(class(&*e), MigrateExit::Refused, "{verb}: {e}");
            assert!(
                e.to_string().contains("unknown flag `--no-such-flag`"),
                "{e}"
            );
        }
    }
}

/// A bad value is usage; a refusal keeps the plain failure code.
#[cfg(feature = "tenancy")]
#[tokio::test]
async fn a_tenancy_refusal_is_not_a_usage_mistake() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pools = crate::tenancy::TenantPools::new(Pool::connect_sqlite(&url).await.unwrap());
    for (args, want) in [
        (&["migrate-registry"][..], MigrateExit::Done),
        (&["create-tenant", "a", "--port", "x"], MigrateExit::Refused),
        (&["list-runs", "--kind", "nope"], MigrateExit::Refused),
        (&["repair-tenant", "ghost"], MigrateExit::Failed),
        (&["drop-tenant", "a", "--confirm", "b"], MigrateExit::Failed),
        (&["show-run", "7"], MigrateExit::Failed),
    ] {
        let run = crate::tenancy::manage::run_with_writer(
            &pools,
            &url,
            &dir,
            argv(args),
            &mut Vec::new(),
        )
        .await;
        let got = match run {
            Ok(()) => MigrateExit::Done,
            Err(e) => class(&e),
        };
        assert_eq!(got, want, "{args:?}");
    }
}
