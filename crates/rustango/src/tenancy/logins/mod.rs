//! Tenant logins on every backend: how a tenant logs in (`TenantAuth`),
//! its derived name and password ([`LoginDeriver`]) and the reach it gets
//! (`GrantPlan`). Nothing here matches on the backend.

mod admin;
mod auth;
mod derive;
mod error;
mod plan;
mod pool;
mod url;

#[allow(unused_imports)] // used by the pools and `ensure-tenant-roles` next
pub(crate) use admin::{can_create, DropData, Fleet, Grantor, LoginAdmin, LoginReport, OwnLogin};
#[allow(unused_imports)] // used by the login service next
pub(crate) use auth::{LoginSupport, TenantAuth};
pub(crate) use pool::{wrong_password, PoolLogin};
pub use derive::{
    LoginDeriver, LoginGeneration, LoginScope, SecretError, SecretProblem, TenantLogin,
    ROLE_SECRET_ENV, ROLE_SECRET_PREVIOUS_ENV,
};
pub use error::{LoginError, LoginStep};
pub use plan::Rights;
#[allow(unused_imports)] // used by the login service next
pub(crate) use plan::{GrantPlan, Migrates, OwnSibling, SharedSibling};
pub(crate) use url::{tls_query_suffix, url_parts};
pub use url::{TenantUrl, UrlProblem};

/// A live server run with its own databases and login, for the pools' tests.
#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
pub(crate) use admin::live_tests::{Run as LiveRun, RUN_SECRET};
