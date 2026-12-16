//! `run-workers`: the job queues and the scheduler without an HTTP listener.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What a `Cli` run starts: the web server or only its workers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Server,
    Workers,
}

/// Why `run-workers` refused to start.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WorkersError {
    /// No `Cli::jobs`, `Cli::tenant_jobs` or `Cli::scheduler` was registered.
    #[error(
        "run-workers: nothing to run; register `Cli::jobs`, `Cli::tenant_jobs` or `Cli::scheduler`"
    )]
    NothingToRun,
    /// Workers wait for migrations, and only engine v2 has a ledger to wait on.
    #[error(
        "run-workers waits for migrations and needs an engine v2 project \
         (`manage dbmigrate adopt`); `[migrate] boot = \"off\"` starts the workers without waiting"
    )]
    NeedsEngineV2,
}

/// `run-workers` takes no flags; `Some` is the usage text to print.
pub(super) fn parse_args(args: &[String]) -> Result<Option<String>, String> {
    const USAGE: &str = "usage: run-workers\n  \
         Runs the job queues and the scheduler without an HTTP server. Waits for \
         migrations, never applies them; stops on SIGTERM.";
    match args {
        [] => Ok(None),
        [h] if h == "--help" || h == "-h" => Ok(Some(USAGE.to_owned())),
        [other, ..] => Err(format!("run-workers: unknown argument `{other}`\n{USAGE}")),
    }
}

/// How often a running worker process logs that it is alive.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(60);

/// Block until `stop` is set, logging a heartbeat every `beat`.
pub(crate) async fn hold_until_stopped(stop: &AtomicBool, beat: Duration) {
    let started = Instant::now();
    let mut last = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if last.elapsed() >= beat {
            last = Instant::now();
            tracing::info!(
                target: "rustango::workers",
                up_secs = started.elapsed().as_secs(),
                "workers running"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_no_flags() {
        assert_eq!(parse_args(&[]), Ok(None));
        assert!(parse_args(&["--help".into()]).unwrap().is_some());
        let err = parse_args(&["--bind".into()]).unwrap_err();
        assert!(err.contains("unknown argument `--bind`"), "{err}");
    }

    #[tokio::test]
    async fn holds_until_the_flag_is_set() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let set = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            set.store(true, Ordering::SeqCst);
        });
        let began = Instant::now();
        hold_until_stopped(&stop, Duration::from_millis(50)).await;
        assert!(began.elapsed() >= Duration::from_millis(250));
    }
}
