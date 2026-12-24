//! A shopper's own orders.

use axum::extract::{Path, Query};
use axum::response::Response;
use rust_decimal::Decimal;
use rustango::api::pagination::Paginator;
use rustango::prelude::*;
use rustango::templates::tera::Context;
use serde::Serialize;
use std::collections::HashMap;

use super::visit::{Oops, Visit};
use crate::models::{Order, OrderLine, OrderStatus};

const PER_PAGE: usize = 20;

#[derive(Serialize)]
struct Shown {
    id: i64,
    day: String,
    status: &'static str,
    total: Decimal,
    name: String,
    address: String,
    city: String,
}

impl Shown {
    fn of(order: Order) -> Option<Self> {
        let day = order.placed_at.get()?;
        Some(Self {
            id: *order.id.get()?,
            day: day.format("%-d %B %Y").to_string(),
            status: match order.status {
                OrderStatus::Placed => "Placed",
                OrderStatus::Shipped => "Shipped",
                OrderStatus::Cancelled => "Cancelled",
            },
            total: order.total,
            name: order.name,
            address: order.address,
            city: order.city,
        })
    }
}

/// `GET /orders`
pub async fn list(
    visit: Visit,
    Query(asked): Query<HashMap<String, String>>,
) -> Result<Response, Oops> {
    let Some(user) = visit.user_id() else {
        return Ok(Visit::sign_in_first("/orders"));
    };
    let own = Order::objects().where_(Order::user.eq(user));
    let count = own.clone().count(visit.pool()).await?;
    let pages = Paginator::new(usize::try_from(count).unwrap_or_default(), PER_PAGE);
    let page = asked.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
    let page = pages.get_page(page).number;
    let orders = own
        .order_by(&[("id", true)])
        .limit(PER_PAGE as i64)
        .offset(i64::try_from((page - 1) * PER_PAGE).unwrap_or_default())
        .fetch(visit.pool())
        .await?;
    let orders: Vec<Shown> = orders.into_iter().filter_map(Shown::of).collect();
    let mut ctx = Context::new();
    ctx.insert("orders", &orders);
    ctx.insert("page", &page);
    ctx.insert("last_page", &pages.num_pages());
    visit.page("orders.html", ctx).await
}

/// `GET /orders/{id}`: another shopper's order is a 404, as no order is.
pub async fn show(visit: Visit, Path(id): Path<String>) -> Result<Response, Oops> {
    let Some(user) = visit.user_id() else {
        return Ok(Visit::sign_in_first(&format!("/orders/{}", number(&id)?)));
    };
    let id = number(&id)?;
    let own = Order::objects()
        .where_(Order::user.eq(user))
        .where_(Order::id.eq(id));
    let order = own.first(visit.pool()).await?.and_then(Shown::of);
    let order = order.ok_or_else(missing)?;
    let lines = OrderLine::objects().where_(OrderLine::order.eq(id));
    let lines = lines.order_by(&[("id", false)]).fetch(visit.pool()).await?;
    let mut ctx = Context::new();
    ctx.insert("order", &order);
    ctx.insert(
        "lines",
        &lines
            .iter()
            .map(|l| (&l.product_name, l.quantity, l.unit_price, l.line_total))
            .collect::<Vec<_>>(),
    );
    visit.page("order.html", ctx).await
}

fn missing() -> Oops {
    Oops::missing("You have no such order.")
}

fn number(id: &str) -> Result<i64, Oops> {
    id.parse().map_err(|_| missing())
}
