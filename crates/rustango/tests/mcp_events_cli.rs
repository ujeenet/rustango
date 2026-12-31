//! `Cli::mcp_events`: which verbs need the session secret, and what refuses
//! to start. One process per case: the setting and the tier are global.

#![cfg(all(feature = "mcp", feature = "manage"))]

use rustango::auth::signed_cookie::SessionSecret;
use rustango::manage::Cli;
use rustango::mcp::McpEvents;
use std::env;

const CHILD: &str = "RUSTANGO_TEST_MCP_EVENTS_CLI";

/// `mode` in a child on the prod tier without a secret: exit code and stderr.
fn run(mode: &str) -> (Option<i32>, String) {
    let out = std::process::Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", "child", "--nocapture"])
        .env(CHILD, mode)
        .env("RUSTANGO_ENV", "prod")
        .env("RUSTANGO_BIND", "127.0.0.1:0")
        .env_remove("RUSTANGO_SESSION_SECRET")
        .env("DATABASE_URL", "sqlite::memory:")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.code(), err)
}

#[tokio::test]
#[ignore = "started by the cases below as a child process"]
async fn child() {
    let Ok(mode) = env::var(CHILD) else {
        return;
    };
    let events = McpEvents::new();
    let cli = match mode.as_str() {
        "single" => Cli::new().mcp_events(events),
        "twice" => {
            let secret = SessionSecret::from_bytes(vec![1; 32]);
            events.secret(secret).install().unwrap();
            Cli::new().tenancy().mcp_events(McpEvents::new())
        }
        _ => Cli::new().tenancy().mcp_events(events),
    };
    let verb = match mode.as_str() {
        "runserver" | "run-workers" => mode.as_str(),
        _ => "version",
    };
    if let Err(e) = cli.run_with_args(vec![verb.to_owned()]).await {
        eprintln!("{e}");
        std::process::exit(3);
    }
}

/// A verb that changes no agent runs without the secret; a server does not.
#[test]
fn only_a_serving_verb_needs_the_secret_at_boot() {
    let (code, err) = run("version");
    assert_eq!(code, Some(0), "{err}");
    for verb in ["runserver", "run-workers"] {
        let (code, err) = run(verb);
        assert_eq!(code, Some(3), "{verb}: {err}");
        assert!(
            err.contains("Cli::mcp_events: ") && err.contains("RUSTANGO_SESSION_SECRET"),
            "{verb}: {err}"
        );
    }
}

/// Another configuration in place, or no `.tenancy()`, stops every verb.
#[test]
fn a_setting_that_would_do_nothing_is_refused() {
    let (code, err) = run("twice");
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("already on in this process"), "{err}");
    let (code, err) = run("single");
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("needs .tenancy()"), "{err}");
}
