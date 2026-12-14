//! Tenant logins on every backend: how a tenant logs in (`TenantAuth`),
//! its derived name and password ([`LoginDeriver`]) and the reach it gets
//! (`GrantPlan`). Nothing here matches on the backend.

mod admin;
mod auth;
mod derive;
mod error;
mod plan;
mod url;

#[cfg_attr(not(feature = "postgres"), allow(unused_imports))] // schema mode only, for now
pub(crate) use admin::{
    can_create, readiness, DropData, Fleet, Grantor, LoginAdmin, OwnLogin, ProbeAt, Readiness,
};
#[allow(unused_imports)] // used by the login service next
pub(crate) use auth::{LoginSupport, TenantAuth};
pub use derive::{
    LoginDeriver, LoginGeneration, LoginScope, SecretError, SecretProblem, TenantLogin,
    ROLE_SECRET_ENV, ROLE_SECRET_PREVIOUS_ENV,
};
pub use error::{LoginError, LoginStep};
pub use plan::Rights;
#[allow(unused_imports)] // used by the login service next
pub(crate) use plan::{GrantPlan, Migrates, OwnSibling, SharedSibling};
pub(crate) use url::{query_pairs, url_parts, TLS_QUERY_KEYS};
pub use url::{TenantUrl, UrlProblem};
