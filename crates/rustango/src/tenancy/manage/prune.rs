//! `prune` in a tenancy project: registry models on the registry, tenant
//! models on each tenant (or the one `--tenant` names), never crossed.

use std::io::Write;

use crate::core::ModelScope;
use crate::orm::prunable::PruneOptions;
use crate::tenancy::error::TenancyError;
use crate::tenancy::pools::TenantPools;
use crate::tenancy::TenantDb;

use super::args::next_value;

const USAGE: &str =
    "prune [--tenant <slug> | --registry] [--model <name>] [--except <name>] [--batch <N>] [--pretend]";

pub(super) async fn prune_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let (mut slug, mut registry_only, mut rest) = (None, false, Vec::new());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--tenant" => slug = Some(next_value(&mut iter, "--tenant")?),
            "--registry" => registry_only = true,
            _ => rest.push(arg.clone()),
        }
    }
    let parsed = crate::manage::migrate::parse_prune_args(&rest)?;
    if parsed.help {
        writeln!(w, "{USAGE}")?;
        writeln!(w)?;
        writeln!(
            w,
            "  Registry prunables run on the registry, tenant ones on every active"
        )?;
        writeln!(w, "  tenant; --tenant or --registry runs one side only.")?;
        return Ok(());
    }
    if registry_only && slug.is_some() {
        return Err(super::args::usage_error(
            "--registry and --tenant name different databases — pass one".into(),
        ));
    }
    // A typo'd slug is an error even when no prunable would run on it.
    let org = match &slug {
        Some(slug) => Some(
            super::api::find_org(pools, slug)
                .await?
                .ok_or_else(|| TenancyError::Validation(format!("tenant `{slug}` not found")))?,
        ),
        None => None,
    };
    crate::manage::migrate::check_prune_names(&parsed)?;
    // The tables `scope` owns that the flags select; `None` when none are left.
    let opts_for = |scope: ModelScope| -> Option<PruneOptions> {
        let only: Vec<String> = crate::orm::prunable::names_in_scope(scope)
            .into_iter()
            .filter(|n| parsed.only.is_empty() || parsed.only.iter().any(|o| o == n))
            .filter(|n| !parsed.except.iter().any(|e| e == n))
            .map(str::to_owned)
            .collect();
        (!only.is_empty()).then(|| PruneOptions {
            only,
            except: Vec::new(),
            batch: parsed.batch,
        })
    };
    let pretend = parsed.pretend;
    let stop = crate::manage::migrate::PruneStop::listen(
        &PruneOptions::default().with_batch(parsed.batch),
        pretend,
    );

    if slug.is_none() {
        writeln!(w, "registry:")?;
        match opts_for(ModelScope::Registry) {
            Some(opts) => {
                crate::manage::migrate::run_prune(&pools.registry_pool(), &opts, pretend, &stop, w)
                    .await?;
            }
            None => writeln!(w, "  no matching registry prunable models")?,
        }
    }
    if registry_only {
        return Ok(());
    }
    let Some(opts) = opts_for(ModelScope::Tenant) else {
        writeln!(w, "tenants: no matching tenant prunable models")?;
        return Ok(());
    };
    if let Some(org) = org {
        let (pool, own) = pools.operator_pool_dyn(&org).await?;
        writeln!(w, "tenant {}:", org.slug)?;
        let r = crate::manage::migrate::run_prune(&pool, &opts, pretend, &stop, w).await;
        if own {
            pool.close().await;
        }
        return r.map_err(Into::into);
    }
    // Every tenant, collecting failures: one broken tenant must not skip the rest.
    let sweep = crate::tenancy::sweep::for_each_tenant(pools, |_org, pool| {
        let (opts, stop) = (opts.clone(), &stop);
        async move {
            let mut out = Vec::new();
            crate::manage::migrate::run_prune(&pool, &opts, pretend, stop, &mut out)
                .await
                .map(|()| out)
        }
    })
    .await?;
    let mut failed = 0;
    for outcome in &sweep.outcomes {
        writeln!(w, "tenant {}:", outcome.slug)?;
        match &outcome.result {
            Ok(out) => w.write_all(out)?,
            Err(e) => {
                failed += 1;
                writeln!(w, "  failed: {e}")?;
            }
        }
    }
    if failed > 0 {
        return Err(TenancyError::Validation(format!(
            "prune failed for {failed} tenant(s)"
        )));
    }
    Ok(())
}
