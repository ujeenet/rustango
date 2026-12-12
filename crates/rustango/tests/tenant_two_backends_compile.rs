//! An app that enables two backends names the backend on every tenant
//! type: `Tenant<Postgres>` and `Tenant<Sqlite>` live side by side, and a
//! third handler stays backend-free with `TenantScope`.
#![cfg(all(feature = "tenancy", feature = "postgres", feature = "sqlite"))]

use axum::{routing::get, Router};
use rustango::sql::sqlx::{Postgres, Sqlite};
use rustango::tenancy::extractors::{Tenant, TenantContext, TenantScope};
use rustango::tenancy::TenantPools;

async fn on_pg(t: Tenant<Postgres>) -> String {
    t.org.slug.clone()
}

async fn on_sqlite(t: Tenant<Sqlite>) -> String {
    t.org.slug.clone()
}

async fn any_backend(s: TenantScope) -> String {
    s.org.slug.clone()
}

#[test]
fn two_backends_name_their_tenant_types() {
    let _router: Router = Router::new()
        .route("/pg", get(on_pg))
        .route("/sqlite", get(on_sqlite))
        .route("/any", get(any_backend));
    // The pool type fixes the backend, so these still infer.
    let _ = |p: rustango::sql::sqlx::Pool<Postgres>| TenantPools::new(p);
    let _: Option<TenantContext<Sqlite>> = None;
}
