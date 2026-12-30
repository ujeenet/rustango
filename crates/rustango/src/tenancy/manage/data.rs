//! `dumpdata` / `loaddata` in a tenancy project: registry models on the
//! registry, tenant models on the `--tenant` pool.

use std::io::Write;

use crate::manage::migrate::DataScope;
use crate::tenancy::error::TenancyError;
use crate::tenancy::pools::TenantPools;
use crate::tenancy::TenantDb;

use super::args::take_valued_flag;

/// Which of the two verbs to run.
#[derive(Clone, Copy)]
pub(super) enum Verb {
    Dump,
    Load,
}

pub(super) async fn data_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    verb: Verb,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let (slug, rest) = take_valued_flag(args, "--tenant")?;
    let org = match slug {
        Some(slug) => Some(
            super::api::find_org(pools, &slug)
                .await?
                .ok_or_else(|| TenancyError::Validation(format!("tenant `{slug}` not found")))?,
        ),
        None => None,
    };
    let (pool, scope) = match &org {
        Some(org) => (
            pools.operator_pool_dyn(org).await?.0,
            DataScope::Tenant {
                schema: org.own_schema(),
            },
        ),
        None => (pools.registry_pool(), DataScope::Registry),
    };
    let run = match verb {
        Verb::Dump => crate::manage::migrate::dumpdata_cmd(&pool, &rest, scope, w).await,
        Verb::Load => crate::manage::migrate::loaddata_cmd(&pool, &rest, scope, w).await,
    };
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        writeln!(
            w,
            "  --tenant <slug>  That tenant's models; without it, the registry's."
        )?;
    }
    run.map_err(TenancyError::Migrate)
}
