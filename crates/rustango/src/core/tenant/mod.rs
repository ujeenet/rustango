//! The tenant a request or a query belongs to: the registry [`Org`]
//! record, its [`TenantSlug`] and the per-request [`RequestTenant`].
//!
//! Low-level on purpose, so cache keys, rate limits, sessions and auth
//! can name the tenant without the fleet code in [`crate::tenancy`].

mod org;
mod request;

pub use org::generation as org_generation;
pub(crate) use org::{effective_schema, redacted_url, BadOrgRow};
pub use org::{BackendKind, Org, OrgGeneration, StorageMode};
pub(crate) use request::{store_dispatched, store_org, DispatchedOrg, RequestPool};
pub use request::{RequestTenant, TenantPathPrefix};

/// The resolved tenant: its slug and registry id. The id tells a purged
/// tenant from a new one that reuses its slug, so tokens and keys bind to it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TenantSlug {
    pub slug: String,
    /// `rustango_orgs.id`.
    pub org_id: i64,
}

impl TenantSlug {
    #[must_use]
    pub fn new(org_id: i64, slug: impl Into<String>) -> Self {
        Self {
            slug: slug.into(),
            org_id,
        }
    }

    /// `None` for an org with no id (not read from the registry): it cannot be bound.
    #[must_use]
    pub fn of(org: &Org) -> Option<Self> {
        org.id.get().map(|&id| Self::new(id, org.slug.clone()))
    }

    /// Whether a credential minted for `slug` / `org_id` belongs to this tenant.
    #[must_use]
    pub(crate) fn binds(&self, slug: &str, org_id: i64) -> bool {
        self.slug == slug && self.org_id == org_id
    }

    /// `#org:<id>:<slug>`: the tenant part of cache keys. Both halves, so a
    /// hand-built id shared by two slugs still keeps them apart.
    #[must_use]
    pub fn namespace(&self) -> String {
        format!("#org:{}:{}", self.org_id, self.slug)
    }
}
