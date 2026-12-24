//! [`TenantPoolsHandle`]: the server's tenant pools, without the backend in
//! the type, for code outside a request.

use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::error::TenancyError;
use super::pools::{BackgroundPool, TenantDb, TenantPools};
use super::sweep::{self, TenantSweep};
use crate::core::tenant::{BadOrgRow, Org};
use crate::sql::Pool;

type Boxed<'a, T> = Pin<Box<dyn Future<Output = Result<T, TenancyError>> + Send + 'a>>;

/// What [`TenantPoolsHandle`] and the sweeps need of a `TenantPools<DB>`.
pub(crate) trait ErasedPools: Send + Sync {
    /// The active tenants, and the registry rows that could not be read.
    fn active(&self) -> Boxed<'_, (Vec<Org>, Vec<BadOrgRow>)>;
    fn background<'a>(&'a self, org: &'a Org) -> Boxed<'a, BackgroundPool>;
    /// As [`TenantPools::ddl_pool`].
    #[cfg(feature = "_dynmodels")]
    fn ddl<'a>(&'a self, org: &'a Org) -> Boxed<'a, Pool>;
    /// The org named `slug` and its pool for manage verbs.
    fn resolve<'a>(&'a self, slug: &'a str) -> Boxed<'a, (Org, Pool)>;
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;
}

impl<DB: TenantDb> ErasedPools for TenantPools<DB> {
    fn active(&self) -> Boxed<'_, (Vec<Org>, Vec<BadOrgRow>)> {
        Box::pin(sweep::active_tenants_reporting(self))
    }

    fn background<'a>(&'a self, org: &'a Org) -> Boxed<'a, BackgroundPool> {
        Box::pin(self.background_pool(org))
    }

    #[cfg(feature = "_dynmodels")]
    fn ddl<'a>(&'a self, org: &'a Org) -> Boxed<'a, Pool> {
        Box::pin(self.ddl_pool(org))
    }

    fn resolve<'a>(&'a self, slug: &'a str) -> Boxed<'a, (Org, Pool)> {
        Box::pin(async move {
            let org = super::manage::api::find_org(self, slug)
                .await?
                .ok_or_else(|| TenancyError::Validation(format!("tenant `{slug}` not found")))?;
            let pool = self.operator_pool_dyn(&org).await?.0;
            Ok((org, pool))
        })
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

/// The server's own [`TenantPools`], for code outside a request: a loop, a
/// queue consumer, an app command. A clone shares the same pools, so a task
/// uses the connections the requests use and respects the same limits.
///
/// [`Cli::tenant_tasks`](crate::manage::Cli::tenant_tasks) and
/// [`CommandContext::tenant_pools`](crate::manage::CommandContext::tenant_pools)
/// hand it out; [`new`](Self::new) wraps pools you built.
#[derive(Clone)]
pub struct TenantPoolsHandle {
    pools: Arc<dyn ErasedPools>,
}

impl std::fmt::Debug for TenantPoolsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantPoolsHandle").finish_non_exhaustive()
    }
}

impl TenantPoolsHandle {
    /// A handle on `pools`.
    #[must_use]
    pub fn new<DB: TenantDb>(pools: Arc<TenantPools<DB>>) -> Self {
        Self { pools }
    }

    /// Every active tenant, as [`active_tenants`](super::active_tenants).
    ///
    /// # Errors
    /// Reading the registry.
    pub async fn active_tenants(&self) -> Result<Vec<Org>, TenancyError> {
        Ok(self.pools.active().await?.0)
    }

    /// Run `f` on `org`'s own pool, as [`with_tenant`](super::with_tenant).
    ///
    /// # Errors
    /// The tenant's pool does not open; `f`'s own result is in the `Ok`.
    pub async fn with_tenant<F, Fut, T>(&self, org: &Org, f: F) -> Result<T, TenancyError>
    where
        F: FnOnce(Pool) -> Fut,
        Fut: Future<Output = T>,
    {
        sweep::with_tenant_on(&*self.pools, org, f).await
    }

    /// Run `f` once per active tenant, one at a time and past failures, as
    /// [`for_each_tenant`](super::for_each_tenant).
    ///
    /// # Errors
    /// Reading the registry; a tenant's failure is in the report.
    pub async fn for_each_tenant<F, Fut, T, E>(
        &self,
        f: F,
    ) -> Result<TenantSweep<T, E>, TenancyError>
    where
        F: Fn(Org, Pool) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        sweep::for_each_on(&*self.pools, f).await
    }

    /// The [`TenantPools`] behind it, when the tenants are on `DB`; for
    /// calls that take them, such as `TenantJobs::for_org`.
    #[must_use]
    pub fn typed<DB: TenantDb>(&self) -> Option<Arc<TenantPools<DB>>> {
        Arc::clone(&self.pools).into_any().downcast().ok()
    }

    /// The org named `slug` and its pool for manage verbs.
    #[cfg_attr(not(feature = "manage"), allow(dead_code))]
    pub(crate) async fn resolve(&self, slug: &str) -> Result<(Org, Pool), TenancyError> {
        self.pools.resolve(slug).await
    }
}
