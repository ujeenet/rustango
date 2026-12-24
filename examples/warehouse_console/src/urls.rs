//! The REST endpoints of the runtime tables.

use std::sync::Arc;

use axum::response::Redirect;
use axum::routing::get;
use axum::Router;
use rustango::tenancy::auth_backends::{ApiKeyBackend, AuthBackend, ModelBackend};
use rustango::tenancy::RouterAuthExt as _;
use rustango_dynmodels::{DynRouter, DynSpecs};

use crate::models::TableSpec;

/// Every runtime table starts with it, so no other table can be named.
pub const PREFIX: &str = "ud_";

/// # Errors
/// A prefix or a spec model the crate refuses.
pub fn api() -> Result<Router, Box<dyn std::error::Error>> {
    // A tenant user signs in with name and password, or with an API key.
    let logins: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend), Arc::new(ApiKeyBackend)];
    let tables = DynRouter::new(DynSpecs::new::<TableSpec>(PREFIX)?)
        .tenant_router("/api/tables")
        .require_auth(logins);
    Ok(Router::new()
        .route("/", get(|| async { Redirect::to("/admin") }))
        .merge(tables))
}
