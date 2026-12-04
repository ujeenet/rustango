//! `sso-deactivate-idle`: switch off idle SSO-made users in every active tenant.

use std::io::Write;

use sqlx::Database;

use crate::tenancy::error::TenancyError;
use crate::tenancy::pools::TenantPools;

const USAGE: &str = "sso-deactivate-idle [--tenant <slug>]";

pub(super) async fn sso_deactivate_idle_cmd<W: Write + Send, DB: Database>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError>
where
    crate::sql::Pool: From<crate::sql::sqlx::Pool<DB>>,
{
    let spec = super::args::Spec {
        verb: "sso-deactivate-idle",
        usage: USAGE,
        switches: &[],
        valued: &["--tenant"],
        max_positionals: 0,
    };
    if args.iter().any(|a| a == "--help" || a == "-h") {
        writeln!(w, "{USAGE}")?;
        writeln!(w)?;
        writeln!(
            w,
            "  Switch off idle SSO-made users in every active tenant, or the one named."
        )?;
        return Ok(());
    }
    let parsed = super::args::parse(args, &spec)?;
    let only = parsed.value("--tenant")?;
    if let Some(slug) = only {
        super::api::find_org(pools, slug)
            .await?
            .ok_or_else(|| TenancyError::Validation(format!("tenant `{slug}` not found")))?;
    }
    let registry = pools.registry_pool();
    let mut sweep = crate::tenancy::sweep::for_each_tenant(pools, |org, pool| {
        let registry = registry.clone();
        let skip = only.is_some_and(|s| s != org.slug);
        async move {
            if skip {
                return Ok(None);
            }
            crate::auth::sso::lifecycle::deactivate_idle(&pool, Some(&registry))
                .await
                .map(Some)
        }
    })
    .await?;
    // Tenants other than the one named were not touched.
    sweep
        .outcomes
        .retain(|o| !matches!(o.result, Ok(None)) && only.is_none_or(|s| s == o.slug));
    if let Some(slug) = only {
        if sweep.outcomes.is_empty() {
            return Err(TenancyError::Validation(format!(
                "tenant `{slug}` is not active"
            )));
        }
    }
    let mut failed = 0;
    for outcome in &sweep.outcomes {
        match &outcome.result {
            Ok(None) => {}
            Ok(Some(run)) if run.failed == 0 => {
                writeln!(w, "{}: {} deactivated", outcome.slug, run.deactivated.len())?
            }
            Ok(Some(run)) => {
                failed += 1;
                writeln!(
                    w,
                    "{}: {} deactivated, {} failed",
                    outcome.slug,
                    run.deactivated.len(),
                    run.failed
                )?;
            }
            Err(e) => {
                failed += 1;
                writeln!(w, "{}: failed: {e}", outcome.slug)?;
            }
        }
    }
    if failed > 0 {
        return Err(TenancyError::Validation(format!(
            "sso-deactivate-idle failed for {failed} tenant(s)"
        )));
    }
    Ok(())
}
