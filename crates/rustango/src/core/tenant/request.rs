//! The tenant a request was routed to, resolved once and read by every layer.
//!
//! `server::Builder`'s dispatcher stores it in the request extensions. A
//! hand-built stack resolves it on first use through the mounted tenant
//! context, and the answer is stored for the layers further in.

use std::sync::Arc;

use axum::http::request::Parts;
use axum::http::Extensions;
use futures_util::future::BoxFuture;

use super::{Org, TenantSlug};

/// A mounted context's org lookup.
pub(crate) type Resolving<'a> = BoxFuture<'a, Result<Option<Arc<Org>>, LookupError>>;

/// Why a lookup gave no usable tenant; stored beside [`RequestTenant::Unknown`].
pub(crate) type LookupError = <Mounted as MountedLookup>::Error;

/// The tenant context mounted on a request. `tenancy`, which owns the
/// contexts, implements [`MountedLookup`] for it: without that impl the crate
/// does not compile, so a mounted context can never read as `Global`.
pub(crate) struct Mounted;

/// The lookup the tenant contexts provide; implemented once, for [`Mounted`].
pub(crate) trait MountedLookup {
    type Error: Clone + std::fmt::Debug + Send + Sync + 'static;
    /// The org of the context mounted on `parts`; `None` when none is.
    fn resolve(parts: &Parts) -> Option<Resolving<'_>>;
    /// Whether a tenant context is mounted on these extensions.
    fn mounted(ext: &Extensions) -> bool;
    /// The error for an org without an id.
    fn no_id(org: &Org) -> Self::Error;
    /// The answer to a request that needs the tenant; `None` when the cause
    /// was not stored, as with an `Unknown` an outer layer set.
    fn refusal(why: Option<&Self::Error>) -> axum::response::Response;
}

/// The one answer to a request whose tenant is [`RequestTenant::Unknown`].
pub(crate) fn refusal(ext: &Extensions) -> axum::response::Response {
    Mounted::refusal(ext.get::<LookupError>())
}

/// Who a request's cache keys, limits and permission checks belong to.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequestTenant {
    /// No tenant by design: no tenant context is mounted, the operator
    /// console, or the Builder's unresolved router.
    Global,
    /// The resolved registry org.
    Tenant(TenantSlug),
    /// A tenant context is mounted and no tenant matched: no tenant, but a
    /// page may still vary on an input the resolver ignored.
    Unmatched,
    /// Resolution failed, or the org has no id. Never shares state.
    Unknown,
}

impl RequestTenant {
    /// The answer stored on the request, if the dispatcher or an earlier
    /// layer already resolved it.
    #[must_use]
    pub fn get(extensions: &Extensions) -> Option<&Self> {
        extensions.get::<Self>()
    }

    /// The request's tenant: the stored answer, else a tenant an outer auth
    /// layer bound, else the mounted tenant context's resolver. No context
    /// mounted is [`Self::Global`]. A resolved answer is stored on `parts`.
    pub async fn resolve(parts: &mut Parts) -> Self {
        if let Some(t) = Self::get(&parts.extensions) {
            return t.clone();
        }
        if let Some(t) = parts.extensions.get::<TenantSlug>() {
            return Self::Tenant(t.clone());
        }
        let Some(pending) = Mounted::resolve(&*parts) else {
            // Not stored: a context mounted further in must still resolve.
            return Self::Global;
        };
        let found = pending.await;
        if let Err(e) = &found {
            tracing::warn!(target: "rustango::tenancy", error = ?e, "tenant resolution failed");
        }
        let found = found.as_ref().map(Option::as_deref).map_err(Clone::clone);
        Self::store(&mut parts.extensions, found)
    }

    /// [`Self::resolve`] for a whole request.
    #[cfg(feature = "cache-page")]
    pub(crate) async fn resolve_request(
        req: axum::http::Request<axum::body::Body>,
    ) -> (axum::http::Request<axum::body::Body>, Self) {
        let (mut parts, body) = req.into_parts();
        let tenant = Self::resolve(&mut parts).await;
        (axum::http::Request::from_parts(parts, body), tenant)
    }

    /// Store the answer for a resolver's result, and why it is `Unknown`. An
    /// org without an id cannot be told from a later one with its slug.
    fn store(ext: &mut Extensions, found: Result<Option<&Org>, LookupError>) -> Self {
        let known = match found {
            Ok(Some(org)) => TenantSlug::of(org)
                .map(Self::Tenant)
                .ok_or_else(|| Mounted::no_id(org)),
            Ok(None) => Ok(Self::Unmatched),
            Err(e) => Err(e),
        };
        ext.remove::<LookupError>();
        let tenant = known.unwrap_or_else(|why| {
            ext.insert(why);
            Self::Unknown
        });
        ext.insert(tenant.clone());
        tenant
    }

    /// `true` when [`Self::resolve`] would answer `Global` only because
    /// nothing is mounted or stored. A layer that must never share across
    /// tenants by mistake treats that as `Unknown`.
    pub(crate) fn unmounted(extensions: &Extensions) -> bool {
        Self::get(extensions).is_none()
            && extensions.get::<TenantSlug>().is_none()
            && !Mounted::mounted(extensions)
    }

    /// The tenant, when there is one.
    #[must_use]
    pub fn tenant(&self) -> Option<&TenantSlug> {
        match self {
            Self::Tenant(t) => Some(t),
            Self::Global | Self::Unmatched | Self::Unknown => None,
        }
    }
}

/// The path prefix a path-prefix tenant is served under (`/acme`), with no
/// trailing slash. The dispatcher strips it before the app's routes, so a
/// handler reads it here to build absolute URLs. Absent on a tenant's own host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TenantPathPrefix(String);

impl TenantPathPrefix {
    /// The prefix, e.g. `/acme`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The prefix the dispatcher stored on this request, if any.
    #[must_use]
    pub fn get(extensions: &Extensions) -> Option<&Self> {
        extensions.get::<Self>()
    }
}

/// The org the dispatcher resolved. Crate-private, so no outer layer can
/// plant one; the tenant extractors read it instead of resolving again.
/// Shared with the resolver cache: layers clone the `Arc`, not the org.
#[derive(Clone)]
pub(crate) struct DispatchedOrg(pub(crate) std::sync::Arc<super::Org>);

/// The dispatched org's data pool, looked up once on first use, so every
/// extractor and the request's `atomic` block get the same pool even when
/// the pool cache evicts or rebuilds it meanwhile.
#[derive(Clone)]
pub(crate) struct RequestPool {
    tenant: TenantSlug,
    pool: std::sync::Arc<tokio::sync::OnceCell<crate::sql::Pool>>,
}

impl RequestPool {
    /// `org`'s pool: the stored one when `org` is the dispatched org, else `lookup`'s.
    pub(crate) async fn get_or_lookup<E>(
        ext: &Extensions,
        org: &super::Org,
        lookup: impl std::future::Future<Output = Result<crate::sql::Pool, E>>,
    ) -> Result<crate::sql::Pool, E> {
        match ext.get::<Self>() {
            Some(s) if TenantSlug::of(org).as_ref() == Some(&s.tenant) => {
                s.pool.get_or_try_init(|| lookup).await.cloned()
            }
            _ => lookup.await,
        }
    }

    /// The schema-alias seed for a request: the dispatched tenant through
    /// its stored pool, else no tenant.
    #[cfg(feature = "tenancy")]
    pub(crate) fn schema_seed(ext: &Extensions) -> crate::sql::schema_alias::Seed {
        match ext.get::<Self>() {
            Some(s) => crate::sql::schema_alias::Seed::Tenant(std::sync::Arc::clone(&s.pool)),
            None => crate::sql::schema_alias::Seed::NoTenant,
        }
    }

    /// Whether `ext` holds a stored pool.
    #[cfg(feature = "_axum")]
    pub(crate) fn stored(ext: &Extensions) -> bool {
        ext.get::<Self>().is_some()
    }
}

/// Store `org` as the request's resolved org, with an empty [`RequestPool`].
pub(crate) fn store_org(ext: &mut Extensions, org: std::sync::Arc<super::Org>) {
    let tenant = TenantSlug::of(&org);
    ext.insert(DispatchedOrg(org));
    match tenant {
        Some(tenant) => ext.insert(RequestPool {
            tenant,
            pool: std::sync::Arc::default(),
        }),
        None => ext.remove::<RequestPool>(),
    };
}

/// Store the dispatcher's answer on `ext`: the [`RequestTenant`] marker, the
/// org, and the prefix when the request is under it. Replaces whatever an
/// outer layer stored.
pub(crate) fn store_dispatched(
    ext: &mut Extensions,
    found: Result<Option<Arc<Org>>, LookupError>,
    prefix: Option<&str>,
) {
    ext.remove::<DispatchedOrg>();
    ext.remove::<RequestPool>();
    ext.remove::<TenantPathPrefix>();
    let org = found.as_ref().ok().cloned().flatten();
    RequestTenant::store(
        ext,
        found.as_ref().map(Option::as_deref).map_err(Clone::clone),
    );
    if let Some(org) = org {
        if let Some(p) = prefix {
            ext.insert(TenantPathPrefix(p.trim_end_matches('/').to_owned()));
        }
        store_org(ext, org);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> Parts {
        axum::http::Request::builder()
            .body(())
            .unwrap()
            .into_parts()
            .0
    }

    #[tokio::test]
    async fn no_context_is_global_and_not_stored() {
        let mut p = parts();
        assert_eq!(RequestTenant::resolve(&mut p).await, RequestTenant::Global);
        assert!(RequestTenant::get(&p.extensions).is_none());
        assert!(RequestTenant::unmounted(&p.extensions));
    }

    #[tokio::test]
    async fn a_stored_answer_wins_over_a_bound_credential() {
        let mut p = parts();
        p.extensions.insert(TenantSlug::new(2, "globex"));
        p.extensions.insert(RequestTenant::Unknown);
        assert_eq!(RequestTenant::resolve(&mut p).await, RequestTenant::Unknown);
        assert!(!RequestTenant::unmounted(&p.extensions));
    }

    #[test]
    fn an_org_without_an_id_is_unknown() {
        let org = crate::testkit::org_with(|o| {
            o.slug = "acme".into();
        });
        let mut ext = Extensions::new();
        assert_eq!(
            RequestTenant::store(&mut ext, Ok(Some(&org))),
            RequestTenant::Unknown
        );
        // Not an outage: trying again does not help.
        assert_eq!(refusal(&ext).status().as_u16(), 500);
        assert_eq!(
            RequestTenant::store(&mut ext, Ok(None)),
            RequestTenant::Unmatched
        );
        assert!(ext.get::<LookupError>().is_none(), "a stale cause");
    }
}
