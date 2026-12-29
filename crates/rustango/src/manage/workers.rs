//! `run-workers`: the job queues and the scheduler without an HTTP listener.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::server::shutdown::{BuiltRouter, Pulse};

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
    /// The shared cache writes to the registry's database, which workers never write.
    #[error(
        "run-workers: the shared cache keeps `{table}` in the registry's database, and workers \
         use only the tenants' databases; give `configure_shared` Redis or a `DatabaseCache` on \
         another database"
    )]
    CacheInRegistry { table: String },
    /// Where the shared cache or the registry lives could not be read.
    #[error(
        "run-workers: cannot tell whether the shared cache is in the registry's database: {0}"
    )]
    CacheUnknown(String),
    /// The registry holds an event bus's table, or that could not be read.
    #[cfg(feature = "sse")]
    #[error("run-workers: {0}")]
    Events(#[from] crate::http::sse::BusError),
}

/// Refuse a shared `DatabaseCache` in the registry's database: workers use only
/// the tenants' databases. A schema tenant's own schema there is allowed.
#[cfg(all(
    feature = "tenancy",
    feature = "cache",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]
pub(crate) async fn refuse_registry_cache(
    cache: Option<crate::cache::BoxedCache>,
    registry: &crate::sql::Pool,
) -> Result<(), WorkersError> {
    use crate::tenancy::db_identity::TablePlace;
    let Some(db) = cache.as_deref().and_then(|c| c.as_database()) else {
        return Ok(());
    };
    let schema = crate::sql::split_qualified(db.table()).0;
    let place = |pool, schema| async move {
        TablePlace::of(pool, schema)
            .await
            .map_err(WorkersError::CacheUnknown)
    };
    let (ours, theirs) = (
        place(db.pool(), schema).await?,
        place(registry, None).await?,
    );
    if ours.is_some() && ours == theirs {
        return Err(WorkersError::CacheInRegistry {
            table: db.table().to_owned(),
        });
    }
    Ok(())
}

/// Refuse every event bus on the registry's `rustango_events`, now and later.
#[cfg(all(feature = "tenancy", feature = "sse"))]
pub(crate) async fn refuse_registry_events(
    registry: &crate::sql::Pool,
) -> Result<(), WorkersError> {
    use crate::http::sse::{forbid_tables, BusError};
    use crate::tenancy::db_identity::TablePlace;
    let place = TablePlace::of(registry, None).await.map_err(BusError::Db)?;
    // `None`: an in-memory SQLite registry, which no other pool reaches.
    let Some(place) = place.map(Arc::new) else {
        return Ok(());
    };
    forbid_tables(Box::new(move |pool| {
        let place = Arc::clone(&place);
        Box::pin(async move { Ok(TablePlace::of(&pool, None).await?.as_ref() == Some(&*place)) })
    }))
    .await?;
    Ok(())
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

/// What the arguments after `run-workers` ask for.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WorkerArgs {
    Run { probe_addr: Option<String> },
    Help(String),
}

pub(super) fn parse_args(args: &[String]) -> Result<WorkerArgs, crate::cli_args::ArgError> {
    const USAGE: &str = "run-workers [--probe-addr <addr>]\n  \
         Runs the job queues and the scheduler without an HTTP server. Waits for \
         migrations, never applies them; stops on SIGTERM.\n  \
         --probe-addr  answer /health and /ready there; beats RUSTANGO_PROBE_ADDR \
         and [workers] probe_addr";
    let mut probe_addr = None;
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) => (n, Some(v.to_owned())),
            None => (flag.as_str(), None),
        };
        match name {
            "--help" | "-h" if inline.is_none() => {
                return Ok(WorkerArgs::Help(format!("usage: {USAGE}")))
            }
            "--probe-addr" => {
                probe_addr = Some(super::serve_args::value(
                    "run-workers",
                    name,
                    inline,
                    &mut iter,
                )?);
            }
            _ => {
                return Err(crate::cli_args::ArgError::unexpected(
                    "run-workers",
                    flag,
                    USAGE,
                ))
            }
        }
    }
    Ok(WorkerArgs::Run { probe_addr })
}

/// The probe address: the flag, then `RUSTANGO_PROBE_ADDR`, then the setting.
pub(super) fn probe_addr(flag: Option<String>, setting: Option<&str>) -> Option<String> {
    let env = || std::env::var("RUSTANGO_PROBE_ADDR").ok();
    flag.or_else(|| env().filter(|a| !a.is_empty()))
        .or_else(|| setting.filter(|a| !a.is_empty()).map(str::to_owned))
}

/// How long `/health` stays 200 without a beat: one comes every [`TICK`].
const PULSE_LIMIT: Duration = Duration::from_secs(30);

/// `run-workers`' `/health` and `/ready`, on their own port.
pub(crate) struct Probes {
    gate: super::boot_gate::BootGate<BuiltRouter>,
    serving: tokio::task::JoinHandle<()>,
}

impl Probes {
    /// Bind `addr`, if set, before the wait for migrations: `/health` is 200
    /// and `/ready` 503 from here on, so a long migration restarts no pod.
    pub(crate) async fn bind(
        addr: Option<&str>,
    ) -> Result<Option<Self>, crate::server::shutdown::BindError> {
        let Some(addr) = addr else {
            return Ok(None);
        };
        let (listener, bound) =
            crate::server::bind(addr, crate::server::shutdown::AddrFrom::Probes).await?;
        tracing::info!(target: "rustango::workers", addr = %bound, "probes on http://{bound}");
        let gate = super::boot_gate::BootGate::default();
        let app = gate.clone();
        let serving = tokio::spawn(async move {
            if let Err(e) = crate::server::shutdown::serve_probes(listener, app).await {
                tracing::error!(target: "rustango::workers", error = %e, "the probe server stopped");
            }
        });
        Ok(Some(Self { gate, serving }))
    }

    /// The workers run: `/ready` pings `pool` until `stop` is set, and
    /// `/health` fails once `pulse` stops, or one of `loops` before the stop.
    fn open(&self, pool: crate::sql::Pool, pulse: Pulse, loops: Vec<Pulse>, stop: Arc<AtomicBool>) {
        let stopped = stop.clone();
        let app = crate::http::health::HealthRouter::new(pool)
            .status_only()
            .live_check(move || {
                // A stopping loop no longer beats; the main pulse covers the drain.
                pulse.beat_within(PULSE_LIMIT)
                    && (stopped.load(Ordering::SeqCst)
                        || loops.iter().all(|p| p.beat_within(PULSE_LIMIT)))
            })
            .check("workers", move || {
                let stopping = stop.load(Ordering::SeqCst);
                async move {
                    if stopping {
                        Err("stopping".to_owned())
                    } else {
                        Ok(())
                    }
                }
            })
            .into_router();
        self.gate.open(BuiltRouter::new(app));
    }
}

impl Drop for Probes {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

/// How often a running worker process logs that it is alive.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(60);

/// What both `run-workers` paths do once the workers are up: open `probes`
/// on `pool`, log, hold until `stop`, then run `shutdown` (scheduler, then
/// queues). The probes answer until it ends; `loops` are the pulses of the
/// worker loops `/health` also follows, such as the tenant job supervisor.
pub(crate) async fn run_until_stopped(
    stop: &Arc<AtomicBool>,
    probes: Option<Probes>,
    pool: crate::sql::Pool,
    loops: Vec<Pulse>,
    shutdown: impl std::future::Future<Output = ()>,
) {
    let pulse = Pulse::new();
    if let Some(p) = &probes {
        p.open(pool, pulse.clone(), loops, stop.clone());
    }
    tracing::info!(target: "rustango::workers", "workers started");
    hold_until_stopped(stop, HEARTBEAT, &pulse).await;
    // Jobs may finish for longer than the limit: keep the pulse meanwhile.
    let beating = async {
        loop {
            pulse.beat();
            tokio::time::sleep(TICK).await;
        }
    };
    tokio::select! {
        () = shutdown => {}
        () = beating => {}
    }
}

/// How often the hold loop looks at the stop flag and beats.
const TICK: Duration = Duration::from_millis(100);

/// Block until `stop` is set, logging a heartbeat every `beat`.
async fn hold_until_stopped(stop: &AtomicBool, beat: Duration, pulse: &Pulse) {
    let started = Instant::now();
    let mut last = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        pulse.beat();
        tokio::time::sleep(TICK).await;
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
    fn takes_only_the_probe_address() {
        let run = |probe_addr: Option<&str>| {
            Ok(WorkerArgs::Run {
                probe_addr: probe_addr.map(str::to_owned),
            })
        };
        let parse =
            |args: &[&str]| parse_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>());
        assert_eq!(parse(&[]), run(None));
        assert_eq!(parse(&["--probe-addr", ":1"]), run(Some(":1")));
        assert_eq!(parse(&["--probe-addr=:1"]), run(Some(":1")));
        assert!(matches!(parse(&["--help"]), Ok(WorkerArgs::Help(_))));
        for bad in [
            &["--probe-addr"][..],
            &["--probe-addr="],
            &["--probe-addr", "--x"],
        ] {
            let err = parse(bad).unwrap_err();
            assert!(
                err.to_string()
                    .contains("run-workers: `--probe-addr` needs a value"),
                "{err}"
            );
        }
        let err = parse(&["--bind"]).unwrap_err();
        assert!(err.to_string().contains("unknown flag `--bind`"), "{err}");
    }

    /// The flag beats the setting, and an empty value is no address.
    #[test]
    fn the_flag_beats_the_setting() {
        let on = |f: Option<&str>, s| probe_addr(f.map(str::to_owned), s);
        assert_eq!(on(Some("f"), Some("s")).as_deref(), Some("f"));
        assert_eq!(on(None, Some("s")).as_deref(), Some("s"));
        assert_eq!(on(None, Some("")), None);
        assert_eq!(on(None, None), None);
    }

    #[cfg(feature = "sqlite")]
    async fn status(app: &impl crate::server::shutdown::App, path: &str) -> (u16, String) {
        use tower::ServiceExt as _;
        let req = axum::http::Request::get(path)
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let code = res.status().as_u16();
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        (code, String::from_utf8(body.to_vec()).unwrap())
    }

    /// `/health` follows the pulse, `/ready` the stop flag, and neither body
    /// names a check.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn probes_follow_the_pulse_and_the_stop_flag() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let probes = Probes::bind(Some("127.0.0.1:0")).await.unwrap().unwrap();
        let app = probes.gate.clone();
        assert_eq!(status(&app, "/health").await.0, 200);
        assert_eq!(status(&app, "/ready").await.0, 503);

        let (pulse, supervisor) = (Pulse::new(), Pulse::new());
        let stop = Arc::new(AtomicBool::new(false));
        probes.open(pool, pulse.clone(), vec![supervisor.clone()], stop.clone());
        let ok = (200, r#"{"status":"ok"}"#.to_owned());
        assert_eq!(status(&app, "/health").await, ok);
        assert_eq!(status(&app, "/ready").await, ok);

        let error = (503, r#"{"status":"error"}"#.to_owned());
        for p in [&pulse, &supervisor] {
            p.stop_for(PULSE_LIMIT * 2);
            assert_eq!(status(&app, "/health").await, error);
            p.beat();
            assert_eq!(status(&app, "/health").await, ok);
        }
        supervisor.stop_for(PULSE_LIMIT * 2);

        // One answer is reused for a second.
        stop.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(status(&app, "/ready").await, error);
        assert_eq!(status(&app, "/health").await, ok, "alive while it stops");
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
        hold_until_stopped(&stop, Duration::from_millis(50), &Pulse::new()).await;
        assert!(began.elapsed() >= Duration::from_millis(250));
    }
}
