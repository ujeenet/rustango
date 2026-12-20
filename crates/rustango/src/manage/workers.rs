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
    /// Nothing the build can run is registered; `register` names what it could.
    #[error("run-workers: nothing to run; register {register}")]
    NothingToRun { register: String },
    /// Workers wait for migrations, and only engine v2 has a ledger to wait on.
    #[error(
        "run-workers waits for migrations and needs an engine v2 project \
         (`manage dbmigrate adopt`); `[migrate] boot = \"off\"` starts the workers without waiting"
    )]
    NeedsEngineV2,
}

/// The registrations `run-workers` can use in this build, as prose.
pub(crate) fn registrable() -> String {
    #[allow(unused_mut)]
    let mut names: Vec<&str> = Vec::new();
    #[cfg(feature = "jobs")]
    names.push("`Cli::jobs`");
    #[cfg(all(feature = "tenancy", feature = "jobs-postgres"))]
    names.push("`Cli::tenant_jobs`");
    #[cfg(all(feature = "jobs", feature = "scheduler"))]
    names.push("`Cli::scheduler`");
    #[cfg(feature = "tenancy")]
    names.push("`Cli::tenant_tasks`");
    match names.as_slice() {
        [] => "a job queue (this build has none: enable `jobs`)".to_owned(),
        [one] => (*one).to_owned(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

/// `Cli::jobs` with `Cli::tenancy`: its queue would live in the registry, which workers never write.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
#[error("Cli::jobs would keep its job table in the tenant registry; use Cli::tenant_jobs, a queue per tenant")]
pub struct JobsUnderTenancy;

/// `Cli::scheduler` with `Cli::tenancy`: its `JobsInit` pool would be the registry's.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
#[error("Cli::scheduler would be handed the tenant registry's pool, which workers never write; under tenancy start your own loop in Cli::tenant_tasks, or dispatch a TenantJobs job")]
pub struct SchedulerUnderTenancy;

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

/// What both `run-workers` paths do once the workers are up: log, hold
/// until `stop`, then run `shutdown` (scheduler, then queues).
pub(crate) async fn run_until_stopped(
    stop: &AtomicBool,
    shutdown: impl std::future::Future<Output = ()>,
) {
    tracing::info!(target: "rustango::workers", "workers started");
    hold_until_stopped(stop, HEARTBEAT).await;
    shutdown.await;
}

/// Block until `stop` is set, logging a heartbeat every `beat`.
async fn hold_until_stopped(stop: &AtomicBool, beat: Duration) {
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
