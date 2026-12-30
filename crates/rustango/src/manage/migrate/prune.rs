//! `prune` and `audit-cleanup`.

use super::*;

// =====================================================================
// `manage prune` — bulk removal of stale rows from `Prunable` models.
// =====================================================================

#[derive(Debug, Default, PartialEq)]
pub(crate) struct PruneArgs {
    /// `--model <table>` (repeatable) — restrict to listed tables.
    pub(crate) only: Vec<String>,
    /// `--except <table>` (repeatable) — skip listed tables.
    pub(crate) except: Vec<String>,
    /// `--pretend` — count matching rows but skip the actual DELETE.
    pub(crate) pretend: bool,
    /// `--batch <N>` — rows per DELETE.
    pub(crate) batch: Option<std::num::NonZeroU32>,
    pub(crate) help: bool,
}

pub(crate) fn parse_prune_args(args: &[String]) -> Result<PruneArgs, MigrateError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(PruneArgs {
            help: true,
            ..PruneArgs::default()
        });
    }
    let parsed = parse(
        args,
        &Spec {
            verb: "prune",
            usage: "prune [--model <name>] [--except <name>] [--batch <N>] [--pretend]",
            switches: &["--pretend", "--dry-run"],
            valued: &["--model", "--except", "--batch"],
            max_positionals: 0,
        },
    )?;
    let names = |flag| parsed.values(flag).into_iter().map(str::to_owned).collect();
    Ok(PruneArgs {
        only: names("--model"),
        except: names("--except"),
        pretend: parsed.has("--pretend") || parsed.has("--dry-run"),
        batch: parsed
            .value("--batch")?
            .map(|v| {
                v.parse().map_err(|_| {
                    MigrateError::Validation(format!(
                        "--batch expects a number of rows from 1, got `{v}`"
                    ))
                })
            })
            .transpose()?,
        help: false,
    })
}

/// Refuse a `--model` or `--except` that names no registered table: ignored,
/// a mistyped `--except` would delete the rows it was to keep.
pub(crate) fn check_prune_names(args: &PruneArgs) -> Result<(), MigrateError> {
    let known = crate::orm::prunable::registered_names();
    let named = args.only.iter().chain(&args.except);
    if let Some(name) = named.into_iter().find(|n| !known.contains(&n.as_str())) {
        return Err(MigrateError::Validation(format!(
            "prune: no prunable table `{name}`; registered: {}",
            if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            }
        )));
    }
    Ok(())
}

/// `manage audit-cleanup [--days <N> | --keep-last <N>] [--yes]`: audit-log
/// retention on the one database, the rule the tenancy verb uses. With
/// neither flag it deletes entries older than `[audit] retention_days`.
pub(super) async fn audit_cleanup_cmd<W: Write>(
    pool: &Pool,
    args: &[String],
    w: &mut W,
) -> Result<(), MigrateError> {
    const USAGE: &str = "audit-cleanup [--days <N> | --keep-last <N>] [--yes]";
    let parsed = parse(
        args,
        &Spec {
            verb: "audit-cleanup",
            usage: USAGE,
            switches: &["--yes"],
            valued: &["--days", "--keep-last"],
            max_positionals: 0,
        },
    )?;
    let number = |flag| -> Result<Option<i64>, MigrateError> {
        let Some(raw) = parsed.value(flag)? else {
            return Ok(None);
        };
        raw.parse().map(Some).map_err(|_| {
            MigrateError::Validation(format!("{flag} expects an integer, got `{raw}`"))
        })
    };
    let (days, keep_last, yes) = (
        number("--days")?,
        number("--keep-last")?,
        parsed.has("--yes"),
    );
    let rule = audit_retention(days, keep_last, yes).map_err(MigrateError::Validation)?;
    let deleted = rule.prune(pool).await?;
    writeln!(w, "audit-cleanup done: deleted={deleted}")?;
    Ok(())
}

/// The `audit-cleanup` rule from its flags; with neither flag, from
/// `[audit] retention_days` (no config files means none).
pub(crate) fn audit_retention(
    days: Option<i64>,
    keep_last: Option<i64>,
    yes: bool,
) -> Result<crate::orm::audit::Retention, String> {
    let configured = if days.is_none() && keep_last.is_none() {
        configured_retention_days()?
    } else {
        None
    };
    crate::orm::audit::Retention::from_flags(days, keep_last, yes, configured)
}

fn configured_retention_days() -> Result<Option<i64>, String> {
    #[cfg(feature = "config")]
    {
        match crate::config::Settings::load_from_env() {
            Ok(s) => Ok(s.audit.retention_days.map(i64::from)),
            Err(e) if e.is_missing_config() => Ok(None),
            Err(e) => Err(format!("audit-cleanup: {e}")),
        }
    }
    #[cfg(not(feature = "config"))]
    Ok(None)
}

/// `manage prune [--model <name>] [--except <name>] [--pretend]` —
/// bulk-delete rows from every model implementing
/// [`crate::orm::prunable::Prunable`] + registered via
/// `register_prunable!`.
///
/// `--pretend` counts matching rows without deleting — useful for
/// previewing the impact against production data. `--model` /
/// `--except` are repeatable; `--except` wins on collision.
///
/// Each model's prune queryset is consulted in inventory order. The
/// FIRST failure short-circuits — successfully-pruned models stay
/// pruned (commits are NOT wrapped in an outer transaction; that
/// would defeat the streaming nature of bulk DELETE). With `--batch` that
/// holds for each batch, and Ctrl-C or SIGTERM stops after the running one.
pub(super) async fn prune_cmd<W: Write>(
    pool: &Pool,
    args: &[String],
    w: &mut W,
) -> Result<(), MigrateError> {
    let parsed = parse_prune_args(args)?;
    if parsed.help {
        writeln!(
            w,
            "prune [--model <name>] [--except <name>] [--batch <N>] [--pretend]"
        )?;
        writeln!(w)?;
        writeln!(
            w,
            "  Bulk-delete stale rows from every model implementing the"
        )?;
        writeln!(
            w,
            "  Prunable trait and registered via `register_prunable!`."
        )?;
        writeln!(w)?;
        writeln!(w, "  --model <name>   Restrict to this table (repeatable).")?;
        writeln!(
            w,
            "  --except <name>  Skip this table (repeatable). Beats --model."
        )?;
        writeln!(
            w,
            "  --batch <N>      Delete N rows at a time. Default: all in one DELETE."
        )?;
        writeln!(
            w,
            "  --pretend        Count matching rows; skip the DELETE."
        )?;
        let names = crate::orm::prunable::registered_names();
        if names.is_empty() {
            writeln!(w)?;
            writeln!(w, "  (no prunable models currently registered)")?;
        } else {
            writeln!(w)?;
            writeln!(w, "  Registered: {}", names.join(", "))?;
        }
        return Ok(());
    }
    check_prune_names(&parsed)?;
    let opts = crate::orm::prunable::PruneOptions {
        only: parsed.only,
        except: parsed.except,
        batch: parsed.batch,
    };
    let stop = PruneStop::listen(&opts, parsed.pretend);
    run_prune(pool, &opts, parsed.pretend, &stop, w).await
}

/// Set once the process is asked to stop, so a batched prune ends after its
/// running batch. One for a whole command: later tenants must see it too.
pub(crate) struct PruneStop {
    asked: std::sync::Arc<std::sync::atomic::AtomicBool>,
    listener: Option<tokio::task::JoinHandle<()>>,
}

impl PruneStop {
    /// Without batches the signals keep their default: they end the process.
    pub(crate) fn listen(opts: &crate::orm::prunable::PruneOptions, pretend: bool) -> Self {
        let asked = std::sync::Arc::<std::sync::atomic::AtomicBool>::default();
        let listener = (opts.batch.is_some() && !pretend).then(|| {
            let asked = std::sync::Arc::clone(&asked);
            let signal = crate::server::shutdown::stop_requested();
            tokio::spawn(async move {
                signal.await;
                asked.store(true, std::sync::atomic::Ordering::Relaxed);
            })
        });
        Self { asked, listener }
    }

    fn asked(&self) -> bool {
        self.asked.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Drop for PruneStop {
    fn drop(&mut self) {
        if let Some(l) = self.listener.take() {
            l.abort();
        }
    }
}

/// Prune (or with `pretend` count) what `opts` selects on `pool`, and report it.
pub(crate) async fn run_prune<W: Write>(
    pool: &Pool,
    opts: &crate::orm::prunable::PruneOptions,
    pretend: bool,
    stop: &PruneStop,
    w: &mut W,
) -> Result<(), MigrateError> {
    use std::ops::ControlFlow;
    if pretend {
        let reports = crate::orm::prunable::prune_pretend(pool, opts)
            .await
            .map_err(|e| MigrateError::during("prune --pretend", e))?;
        if reports.is_empty() {
            writeln!(w, "prune --pretend: no matching prunable models")?;
        } else {
            writeln!(w, "prune --pretend: would delete:")?;
            for r in &reports {
                writeln!(w, "  - {}: {} row(s)", r.table, r.rows)?;
            }
        }
    } else {
        if stop.asked() {
            return Err(MigrateError::Validation(
                "prune: stopped before it began".into(),
            ));
        }
        // Rows deleted per table so far, for a run that fails half-way.
        let mut done = std::collections::BTreeMap::new();
        let result = crate::orm::prunable::prune_each_batch(pool, opts, |r| {
            done.insert(r.table.clone(), r.rows);
            if stop.asked() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .await;
        let total: u64 = done.values().sum();
        let reports = result.map_err(|e| {
            let text = format!("prune: {e} ({total} row(s) were deleted before)");
            MigrateError::told(text, e)
        })?;
        if stop.asked() {
            return Err(MigrateError::Validation(format!(
                "prune: stopped, {total} row(s) deleted; run it again for the rest"
            )));
        }
        if reports.is_empty() {
            writeln!(w, "prune: no matching prunable models")?;
        } else {
            writeln!(w, "prune: deleted {total} row(s):")?;
            for r in &reports {
                writeln!(w, "  - {}: {} row(s)", r.table, r.rows)?;
            }
        }
    }
    Ok(())
}
