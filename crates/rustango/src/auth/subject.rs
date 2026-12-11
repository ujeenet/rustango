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
#[derive(Clone, Copy, Debug)]
pub(crate) struct Verified(pub(crate) ActingSubject);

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

    /// The subject a mounted [`SubjectResolver`] verified for this request.
    #[must_use]
    pub fn from_parts(parts: &Parts) -> Option<Self> {
        parts.extensions.get::<Verified>().map(|v| v.0)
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

/// Replace any subject on `parts` with what `resolver` decides now.
pub(crate) async fn publish<R: SubjectResolver>(resolver: &R, parts: &mut Parts) {
    parts.extensions.remove::<Verified>();
    let Some(principal) = Principal::from_parts(parts) else {
        return;
    };
    if let Some(subject) = resolver.resolve(&principal, parts).await {
        parts.extensions.insert(Verified(subject));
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

    #[test]
    fn another_kind_does_not_scope() {
        let mut p = parts();
        p.extensions
            .insert(Verified(ActingSubject::new("vendor", 7)));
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
}
