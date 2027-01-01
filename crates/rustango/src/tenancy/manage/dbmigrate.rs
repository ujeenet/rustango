//! `manage dbmigrate` under tenancy (11.1, 8.3): `apply`, `down`, `status`,
//! `check --drift` and `sql` work per database, the registry and each tenant.

use super::args;
use crate::cli_args::Spec;
use crate::migrate;
use crate::migrate::v2::{cli, ledger, load};
use crate::server::shutdown::StopOnSignal;
use std::io::Write;
use std::path::Path;

use crate::migrate::v2::cli::{drift_report, Back, Drift, Fleet, Out};
use crate::migrate::v2::run::{self, Options, RunAs};
use crate::migrate::v2::state::Backend;
use crate::migrate::MigrateError;
use crate::sql::Pool;
use crate::tenancy::error::TenancyError;
use crate::tenancy::migrate_v2::{self as fleet, FleetOptions, Only, Reached, Tenants};
use crate::tenancy::pools::TenantPools;
use crate::tenancy::TenantDb;
use std::collections::BTreeMap;

/// The fleet of one tenancy CLI call.
pub(super) struct FleetCli<'a, DB: TenantDb> {
    pub(super) pools: &'a TenantPools<DB>,
    pub(super) registry_url: &'a str,
}

fn back_to_migrate(e: TenancyError) -> MigrateError {
    match e {
        TenancyError::Migrate(e) => e,
        TenancyError::Usage(e) => e.into(),
        // A database that is away is "try again", never a refusal.
        TenancyError::Exec(e) => e.into(),
        TenancyError::Driver(e) => e.into(),
        TenancyError::Io(e) => e.into(),
        // The dispatcher wraps it again: one prefix, not two.
        other => MigrateError::Validation(other.refusal().unwrap_or_else(|| other.to_string())),
    }
}

impl<DB: TenantDb> Fleet for FleetCli<'_, DB> {
    fn registry(&self) -> Pool {
        self.pools.registry_pool()
    }

    async fn apply(&self, dir: &Path, args: &[String], w: Out<'_>) -> Result<(), MigrateError> {
        apply(self, dir, args, w).await.map_err(back_to_migrate)
    }

    async fn down(&self, dir: &Path, args: &[String], w: Out<'_>) -> Result<(), MigrateError> {
        down(self, dir, args, w).await.map_err(back_to_migrate)
    }

    async fn status(&self, dir: &Path, args: &[String], w: Out<'_>) -> Result<(), MigrateError> {
        status(self, dir, args, w).await.map_err(back_to_migrate)
    }

    async fn drift(&self, dir: &Path, args: &[String], w: Out<'_>) -> Result<(), MigrateError> {
        drift(self, dir, args, w).await.map_err(back_to_migrate)
    }

    async fn backends(&self) -> Result<Vec<Backend>, MigrateError> {
        fleet::backends(&self.pools.registry_pool())
            .await
            .map_err(back_to_migrate)
    }

    async fn prune_gate(
        &self,
        dir: &Path,
        folder: &Path,
        id: &str,
    ) -> Result<crate::migrate::v2::squash::PruneGate, MigrateError> {
        fleet::prune_gate(self.pools, dir, folder, self.registry_url, id)
            .await
            .map_err(back_to_migrate)
    }
}

/// `apply`'s flags under tenancy: the fleet's rollout flags and `--plan`.
const APPLY_USAGE: &str = "dbmigrate apply [--plan | --dry-run] [--max-failures N | --fail-fast] \
    [--parallel K] [--canary a,b] [--active-only | --include-inactive] [--phase expand] \
    [--allow-mixed-heads] [--abandon-fleet-run] [--registry | --tenant <slug>] \
    [--accept-drift <why>] [--accept-step-change <step> --reason <why>] [--accept-archive-size] \
    [--accept-failover <why>] [--resume-forward]   the registry chain, then every tenant";

/// Rollout flags (8.3), and whether `--plan` was given.
fn fleet_flags(args: &[String]) -> Result<(FleetOptions, bool), TenancyError> {
    let parsed = args::parse(
        args,
        &super::args::Spec {
            verb: "dbmigrate apply",
            usage: APPLY_USAGE,
            switches: &[
                "--plan",
                "--dry-run",
                "--fail-fast",
                "--active-only",
                "--include-inactive",
                "--allow-mixed-heads",
                "--abandon-fleet-run",
                "--registry",
                "--accept-archive-size",
                "--resume-forward",
            ],
            valued: &[
                "--max-failures",
                "--parallel",
                "--canary",
                "--phase",
                "--tenant",
                "--accept-drift",
                "--accept-step-change",
                "--reason",
                "--accept-failover",
            ],
            max_positionals: 0,
        },
    )?;
    let number = |flag: &str| -> Result<Option<usize>, TenancyError> {
        parsed
            .value(flag)?
            .map(|v| {
                v.parse::<usize>()
                    .map_err(|_| TenancyError::Validation(format!("{flag} {v}: a number")))
            })
            .transpose()
    };
    if parsed.has("--active-only") && parsed.has("--include-inactive") {
        return Err(TenancyError::Validation(
            "--active-only and --include-inactive: pick one".into(),
        ));
    }
    let expand_only = match parsed.value("--phase")? {
        None => false,
        Some("expand") => true,
        Some(v) => {
            return Err(TenancyError::Validation(format!(
                "--phase {v}: only `expand`; a plain run applies contract files"
            )))
        }
    };
    let max_failures = match (number("--max-failures")?, parsed.has("--fail-fast")) {
        (Some(_), true) => {
            return Err(TenancyError::Validation(
                "--max-failures and --fail-fast: pick one".into(),
            ))
        }
        (m, fast) => m.or(fast.then_some(0)),
    };
    let overrides = crate::migrate::v2::cli::Overrides::of(&parsed)?;
    let only = match (parsed.has("--registry"), parsed.value("--tenant")?) {
        (true, Some(_)) => {
            return Err(TenancyError::Validation(
                "--registry and --tenant: pick one".into(),
            ))
        }
        (true, None) => Some(Only::Registry),
        (false, Some(slug)) => Some(Only::Tenant(slug.to_owned())),
        // Each database's drift is its own to look at first.
        (false, None) if overrides.drift.is_some() => {
            return Err(TenancyError::Validation(
                "--accept-drift is for one database: add --tenant <slug> or --registry".into(),
            ))
        }
        (false, None) => None,
    };
    let fo = FleetOptions {
        only,
        overrides,
        max_failures,
        parallel: number("--parallel")?.unwrap_or(1),
        canaries: parsed
            .value("--canary")?
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        active_only: parsed.has("--active-only"),
        expand_only,
        allow_mixed_heads: parsed.has("--allow-mixed-heads"),
        abandon: parsed.has("--abandon-fleet-run"),
        migrator: fleet::MigratorLogin::from_env()?,
        ..FleetOptions::default()
    };
    Ok((fo, parsed.has("--plan") || parsed.has("--dry-run")))
}

/// The registry chain, then every tenant's, and the report; with `--plan`
/// each one's statements and nothing written. Failed tenants are listed
/// with their error class; any failure exits non-zero.
async fn apply<DB: TenantDb>(
    f: &FleetCli<'_, DB>,
    dir: &Path,
    args: &[String],
    w: Out<'_>,
) -> Result<(), TenancyError> {
    let (mut fo, plan) = fleet_flags(args)?;
    if plan {
        let mut refused = 0;
        // Boxed: the fleet futures are large in debug builds.
        let planned = Box::pin(fleet::plan_fleet(f.pools, dir, f.registry_url, &fo)).await?;
        for (label, planned) in planned {
            writeln!(w, "-- {label}")?;
            match planned {
                Ok(lines) if lines.is_empty() => writeln!(w, "nothing to apply")?,
                Ok(lines) => {
                    for l in lines {
                        writeln!(w, "{l}")?;
                    }
                }
                Err(e) => {
                    refused += 1;
                    writeln!(w, "refused: {e}")?;
                }
            }
        }
        if refused > 0 {
            return Err(TenancyError::Validation(format!(
                "{refused} database(s) would refuse; see the plan above"
            )));
        }
        return Ok(());
    }
    // SIGTERM or Ctrl-C: each tenant finishes its unit in flight, then it stops (6.11).
    let on_signal = StopOnSignal::listen();
    fo.stop = Some(on_signal.flag());
    let report = Box::pin(fleet::run_fleet(f.pools, dir, f.registry_url, &fo)).await?;
    drop(on_signal);
    writeln!(
        w,
        "registry: applied {} migration(s)",
        report.registry.len()
    )?;
    for id in &report.registry {
        writeln!(w, "  + {id}")?;
    }
    for warning in &report.warnings {
        writeln!(w, "registry: warning: {warning}")?;
    }
    for t in &report.tenants {
        match (&t.error_class, &t.error) {
            (Some(class), Some(e)) => writeln!(w, "tenant {}: failed ({class}): {e}", t.slug)?,
            (Some(class), None) => writeln!(w, "tenant {}: failed ({class})", t.slug)?,
            (None, _) => writeln!(
                w,
                "tenant {}: applied {} migration(s)",
                t.slug,
                t.applied.len()
            )?,
        }
        // Said once for the registry, so not again for each tenant.
        for warning in t.warnings.iter().filter(|w| !report.warnings.contains(w)) {
            writeln!(w, "tenant {}: warning: {warning}", t.slug)?;
        }
    }
    for slug in &report.skipped {
        writeln!(w, "tenant {slug}: skipped, not run")?;
    }
    if report.stopped {
        writeln!(
            w,
            "stopped: a canary failed or the failure limit was passed"
        )?;
    }
    if let Some(e) = report.stop_error() {
        return Err(e);
    }
    let failed = report.failed().count();
    if failed > 0 {
        return Err(TenancyError::Migrate(MigrateError::TenantsFailed {
            failed,
            total: report.tenants.len() + report.skipped.len(),
            skipped: report.skipped.len(),
        }));
    }
    Ok(())
}

const DOWN: Spec<'static> = Spec {
    verb: "dbmigrate down",
    usage: "dbmigrate down [<n> | --to <id>] (--registry | --tenant <slug> | --all-tenants) \
            [--plan | --dry-run] [--accept-data-loss] [--cascade] [--abandon-fleet-run]   \
            tenants roll back before the registry",
    switches: &[
        "--registry",
        "--all-tenants",
        "--plan",
        "--dry-run",
        "--accept-data-loss",
        "--cascade",
        "--abandon-fleet-run",
    ],
    valued: &["--to", "--tenant"],
    max_positionals: 1,
};

/// `down` under tenancy (8.4): the chosen tenants first, then with
/// `--registry` the registry, under the fleet lock. The first failure
/// stops it, so the registry never rolls back past a tenant.
async fn down<DB: TenantDb>(
    f: &FleetCli<'_, DB>,
    dir: &Path,
    args: &[String],
    w: Out<'_>,
) -> Result<(), TenancyError> {
    let p = crate::cli_args::parse(args, &DOWN)?;
    let back = Back::of(&p).map_err(TenancyError::Migrate)?;
    let tenants = match (p.value("--tenant")?, p.has("--all-tenants")) {
        (Some(_), true) => {
            return Err(TenancyError::Validation(
                "--tenant and --all-tenants: pick one".into(),
            ))
        }
        (Some(slug), false) => Some(Tenants::One(slug)),
        (None, true) => Some(Tenants::All),
        (None, false) => None,
    };
    let registry_too = p.has("--registry");
    if tenants.is_none() && !registry_too {
        return Err(TenancyError::Validation(format!(
            "under tenancy `down` needs --registry, --tenant <slug> or --all-tenants — usage: {}",
            DOWN.usage
        )));
    }
    let registry = f.pools.registry_pool();
    // SIGTERM or Ctrl-C: the unit in flight finishes, no further database starts.
    let on_signal = StopOnSignal::listen();
    let cmd = DownCmd {
        back: &back,
        tenants,
        registry_too,
        abandon: p.has("--abandon-fleet-run"),
        stop: on_signal.flag(),
    };
    let (reg, cmd) = (&registry, &cmd);
    fleet::under_fleet_lock(reg, Some(&*cmd.stop), None, || {
        down_locked(f, dir, cmd, reg, w)
    })
    .await
}

/// One `down` command under tenancy.
struct DownCmd<'a> {
    back: &'a Back<'a>,
    tenants: Option<Tenants<'a>>,
    registry_too: bool,
    abandon: bool,
    /// Set by a shutdown signal.
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl DownCmd<'_> {
    /// `opts` with the shutdown flag.
    fn stoppable(&self, opts: Options) -> Options {
        Options {
            stop: Some(self.stop.clone()),
            ..opts
        }
    }

    /// Before the next database: a shutdown already came.
    fn halted(&self) -> Result<(), TenancyError> {
        if self.stop.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(TenancyError::Migrate(MigrateError::Stopped(
                "a shutdown signal; later databases were not rolled back".to_owned(),
            )));
        }
        Ok(())
    }

    /// The command as its fleet record names it: a rerun of the same one
    /// resumes that record.
    fn spec(&self) -> String {
        let how = match self.back.to() {
            Some(to) => format!("--to {to}"),
            None => self.back.steps().to_string(),
        };
        let scope = match &self.tenants {
            Some(Tenants::All) => " --all-tenants".to_owned(),
            Some(Tenants::One(slug)) => format!(" --tenant {slug}"),
            None => String::new(),
        };
        let reg = if self.registry_too { " --registry" } else { "" };
        format!("down {how}{scope}{reg}")
    }
}

/// A `down` run's record detail: the command, and for a count of steps the
/// head each database keeps (8.4), resolved once.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct DownDetail {
    spec: String,
    /// Slug, or [`REGISTRY`], to the newest `app:id` it keeps (`None`: none).
    heads: BTreeMap<String, Option<String>>,
}

/// The registry's key in [`DownDetail::heads`]; no slug is empty.
const REGISTRY: &str = "";

async fn down_locked<DB: TenantDb>(
    f: &FleetCli<'_, DB>,
    dir: &Path,
    cmd: &DownCmd<'_>,
    registry: &Pool,
    w: Out<'_>,
) -> Result<(), TenancyError> {
    let spec = cmd.spec();
    let reg_opts = || {
        cmd.back.opts(Options {
            run_as: RunAs::Registry,
            ..Options::default()
        })
    };
    // A `down N` rerun while that run is open goes to the same heads.
    let open = ledger::fleet_open_down(registry).await?;
    let resumed = match &open {
        Some((id, detail)) => {
            let d: DownDetail = detail
                .as_deref()
                .and_then(|d| serde_json::from_str(d).ok())
                .unwrap_or_default();
            if d.spec == spec {
                Some((id.clone(), d))
            } else if cmd.back.to().is_some() || cmd.abandon {
                None
            } else {
                return Err(TenancyError::Validation(format!(
                    "fleet run {id} (`{}`) did not finish: rerun that command to finish it, roll \
                     back with `--to <id>`, or pass --abandon-fleet-run",
                    d.spec
                )));
            }
        }
        None => None,
    };
    let heads = match &resumed {
        Some((_, d)) => d.heads.clone(),
        None if cmd.back.to().is_some() => BTreeMap::default(),
        None => resolve_heads(f, cmd, registry, &reg_opts()).await?,
    };
    if cmd.back.dry_run() {
        return Box::pin(down_each(f, dir, cmd, &heads, registry, w)).await;
    }
    let run_id = if let Some((id, _)) = resumed {
        ledger::fleet_reopen(registry, &id).await?;
        id
    } else {
        if let Some((id, _)) = &open {
            ledger::fleet_abandon(registry, id).await?;
        }
        let project = load::load_project(dir)
            .map_err(|e| TenancyError::Migrate(MigrateError::Validation(e.to_string())))?;
        let id = run::new_run_id();
        let detail = DownDetail {
            spec,
            heads: heads.clone(),
        };
        ledger::fleet_open(
            registry,
            &id,
            crate::migrate::v2::ledger::FleetRun::Down,
            &run::plan_hash(&project),
            cmd.abandon,
            run::STALE_AFTER,
            Some(&serde_json::to_string(&detail).map_err(MigrateError::from)?),
        )
        .await?;
        id
    };
    let result = fleet::beating(
        registry,
        None,
        migrate::boxed(|| down_each(f, dir, cmd, &heads, registry, w)),
    )
    .await;
    let state = match &result {
        Ok(()) => "succeeded",
        Err(TenancyError::Migrate(MigrateError::Stopped(_))) => "stopped",
        Err(_) => "failed",
    };
    ledger::fleet_close(registry, &run_id, state).await?;
    result
}

/// For a count of steps, the head each chosen database keeps, read once
/// before anything rolls back.
async fn resolve_heads<DB: TenantDb>(
    f: &FleetCli<'_, DB>,
    cmd: &DownCmd<'_>,
    registry: &Pool,
    reg_opts: &Options,
) -> Result<BTreeMap<String, Option<String>>, TenancyError> {
    let steps = cmd.back.steps();
    let untouched = |slug: &str, e: TenancyError| {
        let text = format!("tenant `{slug}`: {e}; nothing was rolled back");
        TenancyError::Migrate(MigrateError::told(text, back_to_migrate(e)))
    };
    let mut heads = BTreeMap::new();
    if let Some(which) = &cmd.tenants {
        for (slug, t) in fleet::targets(f.pools, f.registry_url, *which).await? {
            let t = match t {
                Reached::Target(t) => t,
                Reached::MissingSchema | Reached::MissingFile(_) => continue,
                Reached::Unreachable(e) => return Err(untouched(&slug, e)),
            };
            let open = t.open().await.map_err(|e| untouched(&slug, e))?;
            let head = run::head_after_down(&open.pool, &fleet::tenant_opts(&t), steps).await;
            open.close().await;
            let head = head.map_err(|e| untouched(&slug, TenancyError::Migrate(e.into())))?;
            heads.insert(slug, head);
        }
    }
    if cmd.registry_too {
        let head = run::head_after_down(registry, reg_opts, steps)
            .await
            .map_err(|e| TenancyError::Migrate(e.into()))?;
        heads.insert(REGISTRY.to_owned(), head);
    }
    Ok(heads)
}

/// Roll each chosen tenant back, then the registry: to `--to`, or to its
/// head in `heads` (one left out was not part of the run).
async fn down_each<DB: TenantDb>(
    f: &FleetCli<'_, DB>,
    dir: &Path,
    cmd: &DownCmd<'_>,
    heads: &BTreeMap<String, Option<String>>,
    registry: &Pool,
    w: Out<'_>,
) -> Result<(), TenancyError> {
    let back = cmd.back;
    let dry = back.dry_run();
    // How many steps reach `key`'s head on `pool`; `None` when it is not in the run.
    let steps_on = |key: &str, pool: &Pool, opts: &Options| {
        let head = heads.get(key).cloned();
        let (pool, opts) = (pool.clone(), opts.clone());
        async move {
            if back.to().is_some() {
                return Ok(Some(0));
            }
            let Some(head) = head else { return Ok(None) };
            run::steps_to_head(&pool, &opts, head.as_deref())
                .await
                .map(Some)
                .map_err(|e| TenancyError::Migrate(e.into()))
        }
    };
    // A plan runs nothing: a tenant that would stop the run is listed and
    // the rest of the plan is still shown.
    let mut refused: Vec<String> = Vec::new();
    if let Some(which) = &cmd.tenants {
        for (slug, t) in fleet::targets(f.pools, f.registry_url, *which).await? {
            let stop = |e: TenancyError| {
                if dry {
                    return e;
                }
                let text = format!(
                    "tenant `{slug}`: {e}; later tenants and the registry were not rolled back: \
                     rerun the same command to finish (it stops at the same targets), or use \
                     `--to <id>`"
                );
                TenancyError::Migrate(MigrateError::told(text, back_to_migrate(e)))
            };
            let ran: Result<Option<run::Report>, TenancyError> = migrate::boxed(|| async {
                let t = match t {
                    Reached::Target(t) => t,
                    Reached::MissingSchema => {
                        writeln!(w, "tenant {slug}: schema missing, nothing to roll back")?;
                        return Ok(None);
                    }
                    Reached::MissingFile(_) => {
                        writeln!(
                            w,
                            "tenant {slug}: database file missing, nothing to roll back"
                        )?;
                        return Ok(None);
                    }
                    Reached::Unreachable(e) => return Err(stop(e)),
                };
                if !dry {
                    cmd.halted()?;
                }
                let open = t.open().await.map_err(stop)?;
                let opts = cmd.stoppable(back.opts(fleet::tenant_opts(&t)));
                // As `apply` does: the migrator owns the tables, the tenant
                // login keeps its rows.
                let secure = || async {
                    if dry {
                        return Ok(());
                    }
                    fleet::secure_migrator(&open.pool, &t).await
                };
                let steps = match secure().await {
                    Ok(()) => steps_on(&slug, &open.pool, &opts).await,
                    Err(e) => Err(e),
                };
                let r = match steps {
                    Ok(None) => Ok(None),
                    Ok(Some(n)) if n == 0 && back.to().is_none() => {
                        Ok(Some(run::Report::default()))
                    }
                    Ok(Some(n)) => back
                        .run_steps(&open.pool, dir, &opts, n)
                        .await
                        .map(Some)
                        .map_err(TenancyError::Migrate),
                    Err(e) => Err(e),
                };
                let recorded = match (&r, dry) {
                    (Ok(Some(rep)), false) if !rep.rolled_back.is_empty() => {
                        fleet::record_head(registry, &t, &open.pool).await
                    }
                    _ => Ok(()),
                };
                // Also after a failure: a table made again has no grants yet.
                let secured = secure().await;
                open.close().await;
                let report = r.map_err(stop)?;
                recorded.map_err(stop)?;
                secured.map_err(stop)?;
                Ok(report)
            })
            .await;
            match ran {
                Ok(Some(report)) => {
                    cli::write_back(w, Some(&format!("tenant {slug}")), &report, dry)?;
                    cli::stopped(w, report.stopped)?;
                }
                Ok(None) => {}
                Err(e) if dry => {
                    let why = e.refusal().unwrap_or_else(|| e.to_string());
                    writeln!(w, "tenant {slug}: refused: {why}")?;
                    refused.push(slug);
                }
                Err(e) => return Err(e),
            }
        }
    }
    if cmd.registry_too {
        if !dry {
            cmd.halted()?;
        }
        let opts = cmd.stoppable(back.opts(Options {
            run_as: RunAs::Registry,
            ..Options::default()
        }));
        let report = match steps_on(REGISTRY, registry, &opts).await? {
            Some(0) if back.to().is_none() => run::Report::default(),
            Some(n) => back.run_steps(registry, dir, &opts, n).await?,
            None => back.run(registry, dir, &opts).await?,
        };
        cli::write_back(w, Some("registry"), &report, dry)?;
        cli::stopped(w, report.stopped)?;
    }
    if !refused.is_empty() {
        return Err(TenancyError::Validation(format!(
            "the run would stop at tenant(s) {} (see above), before later tenants and the \
             registry; nothing ran",
            refused.join(", ")
        )));
    }
    Ok(())
}

/// `status` for the registry, then each tenant.
async fn status<DB: TenantDb>(
    f: &FleetCli<'_, DB>,
    dir: &Path,
    args: &[String],
    w: Out<'_>,
) -> Result<(), TenancyError> {
    args::no_args(args, "dbmigrate status")?;
    let project = load::load_project(dir)
        .map_err(|e| TenancyError::Migrate(MigrateError::Validation(e.to_string())))?;
    let registry = f.pools.registry_pool();
    let reg = Options {
        run_as: RunAs::Registry,
        ..Options::default()
    };
    writeln!(w, "registry:")?;
    for l in crate::migrate::v2::cli::status_lines(&registry, &project, &reg).await? {
        writeln!(w, "  {l}")?;
    }
    for (slug, t) in fleet::targets(f.pools, f.registry_url, Tenants::All).await? {
        writeln!(w, "tenant {slug}:")?;
        let lines = match t {
            Reached::Unreachable(e) => Err(e.to_string()),
            Reached::MissingSchema => Ok(vec!["schema missing".to_owned()]),
            Reached::MissingFile(_) => Ok(vec!["database file missing".to_owned()]),
            Reached::Target(t) => match t.open().await {
                Err(e) => Err(e.to_string()),
                Ok(open) => {
                    let opts = fleet::tenant_opts(&t);
                    let r = cli::status_lines(&open.pool, &project, &opts).await;
                    open.close().await;
                    r.map_err(|e| e.to_string())
                }
            },
        };
        match lines {
            Ok(lines) => {
                for l in lines {
                    writeln!(w, "  {l}")?;
                }
            }
            Err(e) => writeln!(w, "  unreachable: {e}")?,
        }
    }
    Ok(())
}

/// `check --drift` for the registry, then each tenant; any difference, or
/// a tenant that cannot be read, fails.
async fn drift<DB: TenantDb>(
    f: &FleetCli<'_, DB>,
    dir: &Path,
    args: &[String],
    w: Out<'_>,
) -> Result<(), TenancyError> {
    let rest: Vec<String> = args.iter().filter(|a| *a != "--drift").cloned().collect();
    args::no_args(&rest, "dbmigrate check --drift")?;
    let project = load::load_project(dir)
        .map_err(|e| TenancyError::Migrate(MigrateError::Validation(e.to_string())))?;
    let mut found = 0usize;
    let mut unread: Option<MigrateError> = None;
    let mut each = |w: &mut (dyn Write + Send),
                    label: &str,
                    r: Result<Option<Drift>, TenancyError>|
     -> Result<(), TenancyError> {
        match r {
            Ok(None) => writeln!(w, "{label}: {}", cli::NOTHING_APPLIED)?,
            Ok(Some(drift)) => {
                found += drift.found.len();
                for d in drift.found.iter().chain(&drift.notes) {
                    writeln!(w, "{label}: {d}")?;
                }
                if drift.found.is_empty() {
                    writeln!(w, "{label}: No drift.")?;
                }
            }
            Err(e) => {
                found += 1;
                writeln!(w, "{label}: unreadable: {e}")?;
                unread.get_or_insert(back_to_migrate(e));
            }
        }
        Ok(())
    };
    let registry = f.pools.registry_pool();
    let missing = |what: &str| {
        Ok(Some(Drift {
            found: vec![what.to_owned()],
            notes: Vec::new(),
        }))
    };
    let reg = drift_report(&registry, &project, RunAs::Registry)
        .await
        .map_err(TenancyError::from);
    each(w, "registry", reg)?;
    for (slug, t) in fleet::targets(f.pools, f.registry_url, Tenants::All).await? {
        let r = match t {
            Reached::Unreachable(e) => Err(e),
            Reached::MissingSchema => missing("schema missing"),
            Reached::MissingFile(_) => missing("database file missing"),
            Reached::Target(t) => match t.open().await {
                Err(e) => Err(e),
                Ok(open) => {
                    let run_as = fleet::tenant_opts(&t).run_as;
                    let r = drift_report(&open.pool, &project, run_as).await;
                    open.close().await;
                    r.map_err(TenancyError::from)
                }
            },
        };
        each(w, &format!("tenant {slug}"), r)?;
    }
    if found > 0 {
        let text =
            format!("dbmigrate check --drift: {found} difference(s) from the migrations' state");
        // A database that did not answer may answer later: its class wins.
        return Err(TenancyError::Migrate(match unread {
            Some(e) => MigrateError::told(text, e),
            None => MigrateError::Validation(text),
        }));
    }
    Ok(())
}
