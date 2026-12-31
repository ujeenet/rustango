//! App hooks that run on a tenant once its migrations are in.

use crate::panic_guard;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::{error, fmt};

use super::error::TenancyError;
use crate::core::tenant::Org;
use crate::sql::Pool;

/// A tenant whose migrations just succeeded: what an
/// [`on_tenant_migrated`](super::TenantPools::on_tenant_migrated) hook gets.
/// Use it inside the hook only: its pool closes after.
#[derive(Clone)]
#[non_exhaustive]
pub struct TenantMigrated {
    org: Org,
    pool: Pool,
    applied: Vec<String>,
}

impl TenantMigrated {
    /// The tenant. A tenant still being provisioned is not active yet.
    #[must_use]
    pub fn org(&self) -> &Org {
        &self.org
    }

    /// The pool the migrations ran on: the tenant's own schema or database.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// The migrations this run applied. Empty when none was pending, also
    /// on the run after one whose hook failed.
    #[must_use]
    pub fn applied(&self) -> &[String] {
        &self.applied
    }
}

impl fmt::Debug for TenantMigrated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TenantMigrated")
            .field("slug", &self.org.slug)
            .field("applied", &self.applied)
            .finish_non_exhaustive()
    }
}

type HookFuture =
    Pin<Box<dyn Future<Output = Result<(), Box<dyn error::Error + Send + Sync>>> + Send>>;

/// The hooks of one [`TenantPools`](super::TenantPools), in the order added.
#[derive(Clone, Default)]
pub(crate) struct MigratedHooks(Vec<Arc<dyn Fn(TenantMigrated) -> HookFuture + Send + Sync>>);

impl MigratedHooks {
    pub(crate) fn push<F, Fut>(&mut self, hook: F)
    where
        F: Fn(TenantMigrated) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), Box<dyn error::Error + Send + Sync>>> + Send + 'static,
    {
        self.0.push(Arc::new(move |m| Box::pin(hook(m))));
    }

    pub(crate) fn extend(&mut self, other: &Self) {
        self.0.extend(other.0.iter().cloned());
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Run them on `org`, whose run applied `applied`; the first failure or
    /// panic stops them and fails the tenant.
    ///
    /// # Errors
    /// [`TenancyError::MigratedHook`].
    pub(crate) async fn run(
        &self,
        org: &Org,
        pool: &Pool,
        applied: Vec<String>,
    ) -> Result<(), TenancyError> {
        if self.is_empty() {
            return Ok(());
        }
        let count = applied.len();
        let migrated = TenantMigrated {
            org: org.clone(),
            pool: pool.clone(),
            applied,
        };
        let all = async {
            for hook in &self.0 {
                let migrated = migrated.clone();
                // The call too: a hook may panic before its first await.
                match panic_guard::catch_unwind(async move { hook(migrated).await }).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => return Err(crate::error::display_chain(&*e).to_string()),
                    Err(p) => {
                        let why = panic_guard::panic_message(&*p);
                        return Err(format!("it panicked: {why}"));
                    }
                }
            }
            Ok(())
        };
        super::sweep::tenant_scope(org.slug.clone(), pool, all)
            .await
            .map_err(|reason| TenancyError::MigratedHook {
                slug: org.slug.clone(),
                applied: count,
                reason,
            })
    }
}
