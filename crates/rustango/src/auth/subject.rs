//! Who a request acts *for*, when that is not the signed-in user.
//!
//! A staff user working a customer's record, a portal login tied to a person
//! row, a delegated session: one account authenticates, rows belong to
//! another subject. [`ActingSubject`] names that subject; an app's
//! [`SubjectResolver`] decides it, and only
//! [`RouterAuthExt::resolve_subject`](crate::tenancy::middleware::RouterAuthExt::resolve_subject)
//! publishes it, so a header, a body or a stray `extensions.insert` never can.
//!
//! ```no_run
//! # use rustango::api::viewset::{OwnedBy, ViewSet};
//! # use rustango::auth::{ActingSubject, Principal, SubjectResolver, UserId};
//! # use rustango::core::Model as _;
//! # use rustango::tenancy::middleware::RouterAuthExt as _;
//! # use axum::http::request::Parts;
//! # #[derive(rustango::Model)] #[rustango(table = "invoice")]
//! # pub struct Invoice { #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>, pub customer_id: i64 }
//! # async fn customer_of(_u: UserId, _p: &mut Parts) -> Option<i64> { None }
//! struct CustomerOfPortalUser;
//!
//! impl SubjectResolver for CustomerOfPortalUser {
//!     async fn resolve(&self, p: &Principal, parts: &mut Parts) -> Option<ActingSubject> {
//!         let id = customer_of(p.user_id(), parts).await?; // your verified lookup
//!         Some(ActingSubject::new("customer", id))
//!     }
//! }
//!
//! # fn main() {
//! let api: axum::Router = ViewSet::for_model(Invoice::SCHEMA, &["id", "customer_id"])
//!     .filter_backend(OwnedBy::subject("customer", "customer_id"))
//!     .tenant_router("/api/invoices")
//!     .resolve_subject(CustomerOfPortalUser); // inside your auth layer
//! # }
//! ```

use std::future::Future;

use axum::http::request::Parts;

use crate::auth::Principal;
use crate::core::tenant::{RequestTenant, TenantSlug};
use crate::core::{Filter, Op, SqlValue};

/// The subject a request acts for: a `kind` the app names (`"customer"`,
/// `"person"`) and that row's id.
///
/// Building one proves nothing. Only a [`SubjectResolver`] mounted with
/// `resolve_subject` makes it visible to [`Self::from_parts`], and so to
/// [`OwnedBy::subject`](crate::api::viewset::OwnedBy::subject).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActingSubject {
    kind: &'static str,
    id: i64,
}

/// The extension key. Crate-private, so only `resolve_subject` can insert it.
/// It names the tenant the subject was verified on: no other tenant's
/// request reads it.
#[derive(Clone, Debug)]
pub(crate) struct Verified {
    subject: ActingSubject,
    tenant: Option<TenantSlug>,
}

/// The tenant `ext` says the request is routed to; `None` when unknown.
fn routed(ext: &axum::http::Extensions) -> Option<Option<TenantSlug>> {
    match RequestTenant::get(ext) {
        Some(RequestTenant::Tenant(t)) => Some(Some(t.clone())),
        Some(RequestTenant::Unknown) => None,
        Some(_) => Some(None),
        None => Some(ext.get::<TenantSlug>().cloned()),
    }
}

impl ActingSubject {
    /// The subject `id` of `kind`.
    #[must_use]
    pub const fn new(kind: &'static str, id: i64) -> Self {
        Self { kind, id }
    }

    /// What sort of row the id names.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        self.kind
    }

    /// The subject row's id.
    #[must_use]
    pub const fn id(&self) -> i64 {
        self.id
    }

    /// The subject a mounted [`SubjectResolver`] verified for this request,
    /// on the tenant it is routed to.
    #[must_use]
    pub fn from_parts(parts: &Parts) -> Option<Self> {
        let v = parts.extensions.get::<Verified>()?;
        (routed(&parts.extensions)? == v.tenant).then_some(v.subject)
    }

    /// The verified subject's id, only when it is of `kind`: a `"vendor"`
    /// subject never scopes `"customer"` rows.
    #[must_use]
    pub fn id_for(parts: &Parts, kind: &str) -> Option<i64> {
        Self::from_parts(parts)
            .filter(|s| s.kind == kind)
            .map(|s| s.id)
    }

    /// Filters for a [`register_queryset_scope!`](crate::register_queryset_scope)
    /// hook: `column = <subject id>`, or no row at all without a `kind` subject.
    ///
    /// `column` is the SQL column. The admin carries no subject, so it sees
    /// no row of a table scoped this way.
    #[must_use]
    pub fn scope(parts: &Parts, kind: &str, column: &'static str) -> Vec<Filter> {
        match Self::id_for(parts, kind) {
            Some(id) => vec![Filter::new(column, Op::Eq, SqlValue::from(id))],
            // Both filters are ANDed: a contradiction, never "no filter".
            None => vec![
                Filter::new(column, Op::IsNull, SqlValue::Bool(true)),
                Filter::new(column, Op::IsNull, SqlValue::Bool(false)),
            ],
        }
    }
}

/// App code that decides which subject a signed-in request acts for: a
/// lookup, or a claim an auth layer already verified.
///
/// Runs only when the request has a [`Principal`]; with none there is no
/// subject. Never trust a header or body field here: that lets the client
/// pick whose rows it reads. `parts` is mutable so extractors such as
/// `Tenant` can run for the lookup's pool.
pub trait SubjectResolver: Send + Sync + 'static {
    /// The subject, or `None` when this principal acts for nobody.
    fn resolve(
        &self,
        principal: &Principal,
        parts: &mut Parts,
    ) -> impl Future<Output = Option<ActingSubject>> + Send;
}

/// Replace any subject on `parts` with what `resolver` decides now. Only a
/// principal bound to the routed tenant (or, with no tenant, bound to none)
/// gets one: another tenant's user id names someone else here.
pub(crate) async fn publish<R: SubjectResolver>(resolver: &R, parts: &mut Parts) {
    parts.extensions.remove::<Verified>();
    let Some(principal) = Principal::from_parts(parts) else {
        return;
    };
    let tenant = match RequestTenant::resolve(parts).await {
        RequestTenant::Unknown => return,
        routed => routed.tenant().cloned(),
    };
    let fits = match (
        crate::auth::access::Binding::to(parts, tenant.as_ref()),
        &tenant,
    ) {
        (crate::auth::access::Binding::Fits, Some(_))
        | (crate::auth::access::Binding::Untenanted, None) => true,
        _ => false,
    };
    if !fits {
        return;
    }
    if let Some(subject) = resolver.resolve(&principal, parts).await {
        parts.extensions.insert(Verified { subject, tenant });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> Parts {
        axum::http::Request::builder()
            .body(())
            .expect("request")
            .into_parts()
            .0
    }

    #[test]
    fn an_inserted_subject_is_not_a_verified_one() {
        let mut p = parts();
        p.extensions.insert(ActingSubject::new("customer", 7));
        assert_eq!(ActingSubject::from_parts(&p), None);
    }

    fn verified(subject: ActingSubject) -> Verified {
        Verified {
            subject,
            tenant: None,
        }
    }

    #[test]
    fn another_kind_does_not_scope() {
        let mut p = parts();
        p.extensions
            .insert(verified(ActingSubject::new("vendor", 7)));
        assert_eq!(ActingSubject::id_for(&p, "vendor"), Some(7));
        assert_eq!(ActingSubject::id_for(&p, "customer"), None);
    }

    #[test]
    fn a_scope_without_a_subject_matches_nothing() {
        let f = ActingSubject::scope(&parts(), "customer", "customer_id");
        assert_eq!(f.len(), 2);
        assert!(f.iter().all(|f| f.op == Op::IsNull));
        assert_ne!(f[0].value, f[1].value);
    }

    struct Fixed(Option<ActingSubject>);

    impl SubjectResolver for Fixed {
        async fn resolve(&self, _p: &Principal, _parts: &mut Parts) -> Option<ActingSubject> {
            self.0
        }
    }

    #[tokio::test]
    async fn no_principal_means_no_subject() {
        let mut p = parts();
        publish(&Fixed(Some(ActingSubject::new("customer", 7))), &mut p).await;
        assert_eq!(ActingSubject::from_parts(&p), None);

        p.extensions
            .insert(Principal::user(crate::auth::UserId::new(1)));
        publish(&Fixed(Some(ActingSubject::new("customer", 7))), &mut p).await;
        assert_eq!(ActingSubject::id_for(&p, "customer"), Some(7));

        // A later resolver that finds nobody clears the earlier subject.
        publish(&Fixed(None), &mut p).await;
        assert_eq!(ActingSubject::from_parts(&p), None);
    }

    fn routed_to(slug: &str) -> Parts {
        let mut p = parts();
        p.extensions
            .insert(RequestTenant::Tenant(TenantSlug::new(2, slug)));
        p
    }

    /// On a tenant route only a principal bound to that tenant gets a subject.
    #[tokio::test]
    async fn a_principal_of_no_or_another_tenant_gets_no_subject() {
        let customer = Fixed(Some(ActingSubject::new("customer", 7)));
        let user = || Principal::user(crate::auth::UserId::new(7));
        for principal in [user(), user().tenant(TenantSlug::new(1, "acme"))] {
            let mut p = routed_to("globex");
            p.extensions.insert(principal);
            publish(&customer, &mut p).await;
            assert_eq!(ActingSubject::from_parts(&p), None);
        }
        let mut p = routed_to("globex");
        p.extensions
            .insert(user().tenant(TenantSlug::new(2, "globex")));
        publish(&customer, &mut p).await;
        assert_eq!(ActingSubject::id_for(&p, "customer"), Some(7));
    }

    /// A subject verified on one tenant is not read on another.
    #[test]
    fn a_subject_is_read_only_on_its_tenant() {
        let subject = ActingSubject::new("customer", 7);
        let on_acme = Verified {
            subject,
            tenant: Some(TenantSlug::new(1, "acme")),
        };
        let mut p = routed_to("globex");
        p.extensions.insert(on_acme.clone());
        assert_eq!(ActingSubject::from_parts(&p), None);
        p.extensions.insert(verified(subject));
        assert_eq!(ActingSubject::from_parts(&p), None);
        let mut p = parts();
        p.extensions.insert(on_acme);
        assert_eq!(ActingSubject::from_parts(&p), None);
        p.extensions.insert(TenantSlug::new(1, "acme"));
        assert_eq!(ActingSubject::from_parts(&p), Some(subject));
    }
}
