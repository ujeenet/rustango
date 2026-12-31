//! `check --deploy` SSO findings across every active tenant.

#[cfg(feature = "admin-sso")]
use crate::tenancy::sso_central;
use std::time::Duration;

use futures_util::StreamExt as _;

use crate::auth::sso::check;
use crate::core::tenant::Org;
use crate::manage::migrate::DeployAuditFindings;
use crate::tenancy::pools::TenantPools;
use crate::tenancy::TenantDb;

/// Tenants checked at once.
const CONCURRENCY: usize = 8;
/// A tenant whose database does not answer in time is reported, not waited on.
const TENANT_TIMEOUT: Duration = Duration::from_secs(10);

/// The shared providers, when they could be read.
#[cfg(feature = "admin-sso")]
type Shared = Option<check::SharedProviders>;
#[cfg(not(feature = "admin-sso"))]
type Shared = ();

/// One tenant's findings.
#[derive(Default)]
struct TenantFindings {
    warnings: Vec<String>,
    #[cfg(feature = "admin-sso")]
    shared: Vec<check::Stranded>,
}

impl TenantFindings {
    fn failed(slug: &str, why: impl std::fmt::Display) -> Self {
        Self {
            warnings: vec![check::tenant_error(slug, why)],
            ..Self::default()
        }
    }
}

/// Shared rows with `central_callback` on while no usable central host is
/// set: every sign-in through them answers `config`.
#[cfg(feature = "admin-sso")]
async fn central_warnings(registry: &crate::sql::Pool) -> Vec<String> {
    use crate::tenancy::sso::SharedSsoProvider;
    if matches!(sso_central::sso_central_host(), Ok(Some(_))) {
        return Vec::new();
    }
    let rows = crate::auth::sso::provider::load_rows(
        crate::query::QuerySet::<SharedSsoProvider>::new(),
        registry,
    )
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            return vec![format!(
                "[sso] could not check the shared SSO providers: {e}"
            )]
        }
    };
    let mut out = Vec::new();
    for row in rows {
        let central =
            sso_central::uses_central(registry, crate::auth::sso::link::LinkSource::Shared, row.id)
                .await;
        if central == Ok(true) {
            out.push(format!(
                "[sso] shared provider `{}` sends sign-ins to the central SSO host, but \
                 [tenancy] sso_central_host is not set or not valid: its sign-ins fail",
                row.slug
            ));
        }
    }
    out
}

/// Providers in each active tenant (own and shared) that refuse every existing user.
pub(super) async fn findings<DB: TenantDb>(pools: &TenantPools<DB>) -> DeployAuditFindings {
    #[cfg(feature = "admin-sso")]
    let registry = pools.registry_pool();
    let mut out = DeployAuditFindings::default();
    // The rest of `check` still runs and reports the registry itself.
    let orgs = match crate::tenancy::sweep::active_tenants_reporting(pools).await {
        Ok((orgs, bad)) => {
            let unread = bad.iter().map(|row| format!("[sso] not checked: {row}"));
            out.warnings.extend(unread);
            orgs
        }
        Err(e) => {
            out.warnings
                .push(format!("[sso] could not list tenants: {e}"));
            return out;
        }
    };
    #[cfg(feature = "admin-sso")]
    match check::shared_risks(&registry).await {
        Ok(found) => out.warnings.extend(
            found
                .iter()
                .map(|r| check::risk_warning("shared provider", r)),
        ),
        Err(e) => out.warnings.push(format!(
            "[sso] could not check the shared SSO providers: {e}"
        )),
    }
    #[cfg(feature = "admin-sso")]
    out.warnings.extend(central_warnings(&registry).await);
    #[cfg(feature = "admin-sso")]
    let shared_rows: Shared = match check::SharedProviders::load(&registry).await {
        Ok(rows) => Some(rows),
        Err(e) => {
            out.warnings.push(format!(
                "[sso] could not check the shared SSO providers: {e}"
            ));
            None
        }
    };
    #[cfg(not(feature = "admin-sso"))]
    let shared_rows: Shared = ();
    let shared_rows = &shared_rows;
    let mut done: Vec<(&Org, TenantFindings)> = futures_util::stream::iter(&orgs)
        .map(|org| async move {
            let found = tokio::time::timeout(TENANT_TIMEOUT, one_tenant(pools, org, shared_rows))
                .await
                .unwrap_or_else(|_| TenantFindings::failed(&org.slug, "timed out"));
            (org, found)
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    done.sort_by(|a, b| a.0.slug.cmp(&b.0.slug));
    #[cfg(feature = "admin-sso")]
    let mut shared: std::collections::BTreeMap<(String, check::Refusal), Vec<String>> =
        Default::default();
    for (_org, found) in done {
        out.warnings.extend(found.warnings);
        #[cfg(feature = "admin-sso")]
        for s in found.shared {
            shared
                .entry((s.slug, s.why))
                .or_default()
                .push(_org.slug.clone());
        }
    }
    #[cfg(feature = "admin-sso")]
    out.warnings.extend(
        shared
            .iter()
            .map(|((slug, why), tenants)| check::shared_warning(slug, *why, tenants)),
    );
    out
}

/// One tenant's own and shared providers that refuse every existing user.
async fn one_tenant<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    #[cfg_attr(not(feature = "admin-sso"), allow(unused_variables))] shared: &Shared,
) -> TenantFindings {
    let tenant = match pools.scoped_pool(org).await {
        Ok(p) => p,
        // A refusal (a missing schema, say) names no secret; not `{e}`: a
        // secrets error can echo the database URL into CI logs.
        Err(e) => {
            let why = e.refusal();
            return TenantFindings::failed(
                &org.slug,
                why.as_deref().unwrap_or("could not open the tenant pool"),
            );
        }
    };
    let mut out = match check::tenant_providers(&tenant).await {
        Ok(found) => TenantFindings {
            warnings: found
                .iter()
                .map(|s| check::tenant_warning(&org.slug, s))
                .collect(),
            ..TenantFindings::default()
        },
        Err(e) => TenantFindings::failed(&org.slug, e),
    };
    match check::tenant_stale_links(&tenant).await {
        Ok(0) => {}
        Ok(n) => out
            .warnings
            .push(check::stale_warning(&format!("tenant `{}`", org.slug), n)),
        Err(e) => out.warnings.push(check::tenant_error(&org.slug, e)),
    }
    if crate::auth::grants::replaced(crate::auth::grants::HolderKind::TenantUser)
        && crate::auth::sso::policy::landing::LandingRules::load(&tenant, Some(&org.slug))
            .await
            .needs_roles()
    {
        out.warnings.push(format!(
            "[sso] tenant `{}`: a landing rule matches a role, but grants come from the app's \
             permission source, so the rule is skipped — match a claim instead",
            org.slug
        ));
    }
    match check::tenant_risks(&tenant).await {
        Ok(found) => {
            let whose = format!("tenant `{}`: provider", org.slug);
            out.warnings
                .extend(found.iter().map(|r| check::risk_warning(&whose, r)));
        }
        Err(e) => out.warnings.push(check::tenant_error(&org.slug, e)),
    }
    #[cfg(feature = "admin-sso")]
    if let Some(rows) = shared {
        match check::shared_providers(rows, &tenant).await {
            Ok(found) => out.shared = found,
            Err(e) => out
                .warnings
                .push(check::tenant_error(&org.slug, format!("shared: {e}"))),
        }
    }
    out
}
