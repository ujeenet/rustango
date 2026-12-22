//! Tenant logins on every backend: how a tenant logs in (`TenantAuth`),
//! its derived name and password
//! ([`LoginDeriver`](crate::tenancy::logins::LoginDeriver)) and the reach
//! it gets (`GrantPlan`). Nothing here matches on the backend.

mod admin;
mod auth;
mod derive;
mod error;
pub(crate) mod fleet;
mod migrator;
mod plan;
mod pool;
mod url;

#[cfg_attr(not(feature = "postgres"), allow(unused_imports))] // schema mode only, for now
pub(crate) use admin::{
    can_create, readiness, Discarded, Fleet, Grantor, LoginAdmin, LoginReport, OwnLogin, ProbeAt,
    Readiness, Rotated,
};
#[allow(unused_imports)] // used by the login service next
pub(crate) use auth::{LoginSupport, TenantAuth};
pub use derive::{
    LoginDeriver, LoginGeneration, LoginScope, SecretError, SecretProblem, TenantLogin,
    ROLE_SECRET_ENV, ROLE_SECRET_PREVIOUS_ENV,
};
pub use error::{KeptGrant, LoginError, LoginStep};
pub(crate) use migrator::{secure_beside_migrator, AppLogin};
pub use plan::Rights;
#[allow(unused_imports)] // used by the login service next
pub(crate) use plan::{GrantPlan, Migrates, OwnSibling, SharedSibling};
pub(crate) use pool::PoolLogin;
#[cfg(feature = "postgres")]
pub(crate) use pool::{refused_login, wrong_password};
pub(crate) use url::{tls_query_suffix, url_parts};
pub use url::{TenantUrl, UrlProblem};

/// A live server run with its own databases and login, for the pools' tests.
#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
pub(crate) use admin::live_tests::{Run as LiveRun, RUN_SECRET};
