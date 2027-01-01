//! The one place that picks a request's tenant context. Auth,
//! sessions and every extractor read it, so with two contexts mounted
//! they still agree on one tenant.

use std::any::Any;
use std::sync::Arc;

use axum::http::request::Parts;
use axum::http::Extensions;

use crate::core::tenant::Org;
use crate::sql::{sqlx, Pool};
use crate::tenancy::middleware::SessionKeys;
use crate::tenancy::TenantDb;
use crate::tenancy::{OrgResolver as _, TenancyError, TenantRegistry};

use super::TenantContext;

/// The tenant context this request uses. With several mounted, a fixed
/// type order wins, not mount order: Postgres, SQLite, then MySQL.
#[derive(Clone, Copy)]
pub(crate) enum MountedTenantContext<'a> {
    #[cfg(feature = "postgres")]
    Pg(&'a Arc<TenantContext<sqlx::Postgres>>),
    #[cfg(feature = "sqlite")]
    Sqlite(&'a Arc<TenantContext<sqlx::Sqlite>>),
    #[cfg(feature = "mysql")]
    MySql(&'a Arc<TenantContext<sqlx::MySql>>),
}

/// Run `$full` on any arm, with the context bound to `$c`.
macro_rules! each {
    ($self:expr, |$c:ident| $full:expr) => {
        match $self {
            #[cfg(feature = "postgres")]
            MountedTenantContext::Pg($c) => $full,
            #[cfg(feature = "sqlite")]
            MountedTenantContext::Sqlite($c) => $full,
            #[cfg(feature = "mysql")]
            MountedTenantContext::MySql($c) => $full,
        }
    };
}

impl<'a> MountedTenantContext<'a> {
    /// The context mounted on `ext`, or `None` when there is none.
    pub(crate) fn of(ext: &'a Extensions) -> Option<Self> {
        macro_rules! pick {
            ($variant:ident, $ctx:ty) => {
                if let Some(c) = ext.get::<Arc<$ctx>>() {
                    return Some(Self::$variant(c));
                }
            };
        }
        #[cfg(feature = "postgres")]
        pick!(Pg, TenantContext<sqlx::Postgres>);
        #[cfg(feature = "sqlite")]
        pick!(Sqlite, TenantContext<sqlx::Sqlite>);
        #[cfg(feature = "mysql")]
        pick!(MySql, TenantContext<sqlx::MySql>);
        None
    }

    /// Copy every tenant context mounted on `ext` into `out`, so a later
    /// lookup on `out` picks the same one as on `ext`.
    #[cfg(feature = "template_views")]
    pub(crate) fn copy_all(ext: &Extensions, out: &mut Extensions) {
        macro_rules! copy {
            ($ctx:ty) => {
                if let Some(c) = ext.get::<Arc<$ctx>>() {
                    out.insert(c.clone());
                }
            };
        }
        #[cfg(feature = "postgres")]
        copy!(TenantContext<sqlx::Postgres>);
        #[cfg(feature = "sqlite")]
        copy!(TenantContext<sqlx::Sqlite>);
        #[cfg(feature = "mysql")]
        copy!(TenantContext<sqlx::MySql>);
    }

    fn erased(self) -> &'a dyn Any {
        each!(self, |c| c as &dyn Any)
    }

    /// This context, if it is a `TenantContext<DB>`.
    pub(crate) fn full<DB: TenantDb>(self) -> Option<&'a Arc<TenantContext<DB>>> {
        self.erased().downcast_ref()
    }

    /// The request's Org: the one the dispatcher resolved, else resolved
    /// against this context's registry.
    pub(crate) async fn resolve(self, parts: &Parts) -> Result<Option<Arc<Org>>, TenancyError> {
        // Under a stripped prefix the path no longer names the tenant.
        if let Some(d) = parts.extensions.get::<crate::core::tenant::DispatchedOrg>() {
            return Ok(Some(Arc::clone(&d.0)));
        }
        each!(self, |c| {
            let registry = TenantRegistry::new(c.pools.registry_pool());
            c.resolver.resolve_shared_in(parts, &registry).await
        })
    }

    /// The signing keys and registry pool of this context.
    pub(crate) fn session_keys(self) -> SessionKeys<'a> {
        each!(self, |c| SessionKeys {
            session: &c.session_secret,
            operator: &c.operator_secret,
            registry: c.pools.registry_pool(),
            #[cfg(feature = "sso")]
            jti: &c.jti,
        })
    }

    /// The tenant pools behind it.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn pools(self) -> Arc<dyn crate::tenancy::pools_handle::ErasedPools> {
        each!(self, |c| c.pools.clone())
    }

    /// `org`'s data pool from this context: the request's stored pool when
    /// `org` is the dispatched org, so every lookup in a request agrees.
    pub(crate) async fn pool_for(self, ext: &Extensions, org: &Org) -> Result<Pool, TenancyError> {
        let pool = Box::pin(crate::core::tenant::RequestPool::get_or_lookup(
            ext,
            org,
            self.lookup(org),
        ))
        .await?;
        Ok(pool)
    }

    async fn lookup(self, org: &Org) -> Result<Pool, TenancyError> {
        each!(self, |c| c.pools.scoped_pool(org).await)
    }
}
