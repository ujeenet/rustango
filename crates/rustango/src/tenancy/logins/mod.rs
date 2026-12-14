//! Tenant logins on every backend: how a tenant logs in ([`TenantAuth`]),
//! its derived name and password ([`LoginDeriver`]) and the reach it gets
//! ([`GrantPlan`]). Nothing here matches on the backend.

mod auth;
mod derive;
mod error;
mod plan;
mod url;

pub use auth::{LoginSupport, TenantAuth};
pub use derive::{
    LoginDeriver, LoginGeneration, LoginScope, SecretError, SecretProblem, TenantLogin,
    ROLE_SECRET_ENV, ROLE_SECRET_PREVIOUS_ENV,
};
pub use error::LoginError;
pub use plan::{GrantPlan, Migrates, OwnSibling, Rights, SharedSibling};
pub(crate) use url::url_parts;
pub use url::TenantUrl;
