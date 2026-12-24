//! The shop's own tables. The code depends on their columns, so they are
//! models with migrations, not runtime tables. Each tenant has its own copy.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use rustango::admin::derived_fields::{AdminDerivedField, DeriveContext, DeriveFuture};
use rustango::auth::User;
use rustango::core::SqlValue;
use rustango::prelude::*;
use rustango::sql::ForeignKey;
use rustango::TextEnum;

/// What one visitor wants to buy. A guest's is found by `token`.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "shop_cart",
    verbose_name = "Cart",
    permissions,
    admin(list_display = "id, user, updated_at", ordering = "-updated_at")
)]
pub struct Cart {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(on_delete = "cascade", unique, related_name = "+")]
    pub user: Option<ForeignKey<User>>,
    #[rustango(max_length = 43, unique, editable = false)]
    pub token: String,
    /// Names the next order, so the same checkout sent twice makes one.
    #[rustango(max_length = 43, editable = false)]
    pub checkout_key: String,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

/// `product` is a key in the runtime table `ud_products`; a model cannot
/// have a foreign key to it.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "shop_cart_line",
    unique_together = "cart, product",
    verbose_name = "Cart line",
    permissions
)]
pub struct CartLine {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(on_delete = "cascade")]
    pub cart: ForeignKey<Cart>,
    pub product: i64,
    #[rustango(min = 1, max = 99)]
    pub quantity: i64,
}

#[derive(TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
pub enum OrderStatus {
    Placed,
    Shipped,
    Cancelled,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "shop_order",
    display = "name",
    verbose_name = "Order",
    permissions,
    admin(
        list_display = "id, name, city, total, status, placed_at",
        list_filter = "status",
        search_fields = "name, city",
        ordering = "-id",
        fieldsets = "Order: status, total, user, placed_at, confirmed_at, returned_at | Send to: name, address, city",
        readonly_fields = "total, user, placed_at, confirmed_at, returned_at"
    )
)]
pub struct Order {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(on_delete = "restrict", index, related_name = "+")]
    pub user: ForeignKey<User>,
    #[rustango(max_length = 43, unique, editable = false)]
    pub checkout_key: String,
    #[rustango(text_enum, max_length = 16, default = "'placed'")]
    pub status: OrderStatus,
    #[rustango(max_length = 100)]
    pub name: String,
    #[rustango(max_length = 200)]
    pub address: String,
    #[rustango(max_length = 100)]
    pub city: String,
    #[rustango(max_digits = 14, decimal_places = 2)]
    pub total: Decimal,
    #[rustango(auto_now_add)]
    pub placed_at: Auto<DateTime<Utc>>,
    /// When the confirmation was sent.
    pub confirmed_at: Option<DateTime<Utc>>,
    /// When the pieces of a cancelled order went back on the shelf.
    pub returned_at: Option<DateTime<Utc>>,
}

/// The pieces of a cancelled order are for sale again, so it stays cancelled.
fn stays_cancelled(ctx: DeriveContext<'_>) -> DeriveFuture<'_> {
    let cancelled = OrderStatus::Cancelled.as_str();
    let was = ctx.before.and_then(|row| row.get("status")?.as_str());
    let now = ctx.values.iter().find(|(column, _)| *column == "status");
    let back = was == Some(cancelled)
        && now.is_some_and(|(_, v)| !matches!(v, SqlValue::String(s) if s == cancelled));
    let answer = match back {
        true => Err("A cancelled order stays cancelled. Ask the shopper to order again.".into()),
        false => Ok(()),
    };
    Box::pin(async move { answer })
}

rustango::core::inventory::submit! {
    AdminDerivedField::new("shop_order", stays_cancelled)
}

/// The name and the price are copies: the product may change or go later.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "shop_order_line",
    display = "product_name",
    verbose_name = "Order line",
    permissions,
    admin(
        list_display = "order, product_name, quantity, unit_price, line_total",
        ordering = "-id",
        readonly_fields = "order, product, product_name, quantity, unit_price, line_total"
    )
)]
pub struct OrderLine {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(on_delete = "cascade")]
    pub order: ForeignKey<Order>,
    pub product: i64,
    #[rustango(max_length = 255)]
    pub product_name: String,
    #[rustango(max_digits = 12, decimal_places = 2)]
    pub unit_price: Decimal,
    pub quantity: i64,
    #[rustango(max_digits = 14, decimal_places = 2)]
    pub line_total: Decimal,
}

// The owner sees what was bought on the page of the order.
rustango::register_admin_inline!(
    parent = "shop_order",
    child = "shop_order_line",
    fk = "order",
    kind = rustango::admin::inlines::InlineKind::Tabular,
    label = "What was bought",
    fields = &["product_name", "quantity", "unit_price", "line_total"],
    readonly_fields = &["product_name", "quantity", "unit_price", "line_total"],
);

/// One for each shopper and product.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "shop_review",
    unique_together = "product, user",
    verbose_name = "Review",
    permissions,
    admin(
        list_display = "product, author, stars, body, created_at",
        list_filter = "stars",
        ordering = "-id"
    )
)]
pub struct Review {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(index)]
    pub product: i64,
    #[rustango(on_delete = "cascade", related_name = "+")]
    pub user: ForeignKey<User>,
    #[rustango(max_length = 60)]
    pub author: String,
    #[rustango(min = 1, max = 5)]
    pub stars: i64,
    #[rustango(max_length = 1000)]
    pub body: String,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}

/// One line of the newest low-stock report.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "shop_low_stock",
    display = "product_name",
    verbose_name = "Low stock line",
    verbose_name_plural = "Low stock",
    permissions,
    admin(list_display = "product_name, stock, checked_at", ordering = "stock")
)]
pub struct LowStock {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 255)]
    pub product_name: String,
    pub stock: i64,
    pub checked_at: DateTime<Utc>,
}

/// What the shop sold on one day (UTC).
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "shop_daily_sales",
    display = "day",
    verbose_name = "Sales day",
    verbose_name_plural = "Daily sales",
    permissions,
    admin(
        list_display = "day, orders, items, revenue, built_at",
        ordering = "-day"
    )
)]
pub struct DailySales {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(unique)]
    pub day: NaiveDate,
    pub orders: i64,
    pub items: i64,
    #[rustango(max_digits = 16, decimal_places = 2)]
    pub revenue: Decimal,
    pub built_at: DateTime<Utc>,
}
