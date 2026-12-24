//! The JSON API: products for everybody, orders for who made them.

use std::collections::HashMap;
use std::sync::Arc;

use axum::http::request::Parts;
use axum::Router;
use rustango::api::viewset::{Nested, OwnedBy, ViewSet};
use rustango::core::{Filter, Model as _, ModelSchema, Op, WhereExpr};
use rustango::sql::Pool;
use rustango::tenancy::auth_backends::{ApiKeyBackend, AuthBackend, ModelBackend};
use rustango::tenancy::RouterAuthExt as _;
use rustango_dynmodels::{DynAccess, DynModelError, DynResolve, DynRouter, DynSpecs, DynView};

use crate::models::{Order, OrderLine};
use crate::tables::{self, CATEGORIES, PRODUCTS};

/// The two tables of the shop. The owner's other tables stay private.
struct Shown(DynSpecs);

#[rustango::async_trait]
impl DynResolve for Shown {
    async fn resolve(
        &self,
        name: &str,
        req: &Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError> {
        match name {
            PRODUCTS | CATEGORIES => self.0.resolve(name, req, pool, cached).await,
            _ => Ok(None),
        }
    }
}

fn shown(view: DynView) -> Result<DynView, DynModelError> {
    let there = |names: &[&'static str]| -> Vec<&'static str> {
        let has = |name: &&&str| view.model().columns().any(|c| c.name == **name);
        names.iter().filter(has).copied().collect()
    };
    let (text, filters) = (there(&["name", "description"]), there(&["category"]));
    let view = view.search_fields(&text)?.filter_fields(&filters)?;
    view.read_only()
        .public_reads()
        .customize(|t| t.filter_backend(on_sale))
}

/// Hides what the owner took off sale, as the pages do.
fn on_sale(_: &HashMap<String, String>, table: &'static ModelSchema) -> Vec<WhereExpr> {
    let on_sale = table.field("on_sale").is_some();
    let only = on_sale.then(|| WhereExpr::Predicate(Filter::new("on_sale", Op::Eq, true)));
    only.into_iter().collect()
}

/// # Errors
/// A prefix the crate refuses.
pub fn api() -> Result<Router, Box<dyn std::error::Error>> {
    let shelf = DynRouter::new(Shown(tables::specs()?.view(shown)))
        .access(DynAccess::Public)
        .tenant_router("/api/shop");
    let own = || OwnedBy::column("user");
    let orders = [
        "id",
        "status",
        "name",
        "address",
        "city",
        "total",
        "placed_at",
    ];
    let orders = ViewSet::for_model(Order::SCHEMA, &orders)
        .read_only()
        .filter_backend(own())
        .tenant_router("/api/orders");
    let lines = [
        "id",
        "product",
        "product_name",
        "unit_price",
        "quantity",
        "line_total",
    ];
    let lines = ViewSet::for_model(OrderLine::SCHEMA, &lines)
        .read_only()
        .nested_under(Nested::new(Order::SCHEMA, "order").parent_filter(own()))
        .tenant_router("/api/orders/{order_id}/lines");
    // Name and password, or an API key.
    let logins: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend), Arc::new(ApiKeyBackend)];
    Ok(Router::new()
        .merge(orders)
        .merge(lines)
        .require_auth(logins)
        .merge(shelf))
}
