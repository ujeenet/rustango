//! From the cart to an order: one transaction takes the stock, writes the
//! order and queues its mail, or none of it happens.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Form;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Extension;
use rust_decimal::Decimal;
use rustango::crypto::random::random_alphanum;
use rustango::forms::{Form as _, FormErrors};
use rustango::http::messages::Level;
use rustango::jobs::{Dispatch, JobError, JobSink as _, TenantJobs, TenantQueue};
use rustango::prelude::*;
use rustango::sql::{
    atomic_retry, AtomicOptions, ExecError, ForeignKey, Isolation, Pool, RetryError, RetryOptions,
    UnsavedRow,
};
use rustango::templates::tera::Context;
use rustango::Form;
use rustango_dynmodels::DynModelError;

use super::cart::{self, Content};
use super::visit::{clean, said, Oops, Visit};
use crate::jobs::ConfirmOrder;
use crate::models::{Cart, CartLine, Order, OrderLine, OrderStatus};
use crate::tables::Shelf;

type Words = HashMap<String, String>;

#[derive(Form, Debug, Clone)]
pub struct SendTo {
    #[form(min_length = 1, max_length = 100)]
    name: String,
    #[form(min_length = 1, max_length = 200)]
    address: String,
    #[form(min_length = 1, max_length = 100)]
    city: String,
    /// The order this page would make; only ever looked up among the
    /// shopper's own.
    #[form(max_length = 43)]
    key: String,
    /// What the shopper saw. Another price now asks again; it sets none.
    seen_total: String,
}

/// `GET /checkout`
pub async fn ask(visit: Visit) -> Result<Response, Oops> {
    if visit.user.is_none() {
        return Ok(Visit::sign_in_first("/checkout"));
    }
    page(&visit, StatusCode::OK, &Words::new(), None).await
}

/// The form, or the cart when that cannot be bought as it is.
async fn page(
    visit: &Visit,
    status: StatusCode,
    posted: &Words,
    errors: Option<&FormErrors>,
) -> Result<Response, Oops> {
    let shelf = Shelf::open(visit.pool()).await?;
    let Some(cart) = cart::find(visit).await? else {
        return Ok(visit.say(Level::Info, "Your cart is empty.", "/cart"));
    };
    let content = cart::content(cart.id.require()?, &shelf, visit.pool()).await?;
    if !content.ready {
        let why = match content.lines.is_empty() {
            true => "Your cart is empty.",
            false => CHANGED,
        };
        return Ok(visit.say(Level::Warning, why, "/cart"));
    }
    let mut ctx = Context::new();
    ctx.insert("cart", &content);
    ctx.insert("key", &cart.checkout_key);
    ctx.insert("form", posted);
    ctx.insert("errors", &errors.map(said).unwrap_or_default());
    visit.page_with(status, "checkout.html", ctx).await
}

const CHANGED: &str = "Something in your cart has changed. Please look at it again.";

/// `POST /checkout`
pub async fn buy(
    visit: Visit,
    Extension(jobs): Extension<TenantJobs>,
    Form(posted): Form<Words>,
) -> Result<Response, Oops> {
    let Some(user) = visit.user_id() else {
        return Ok(Visit::sign_in_first("/checkout"));
    };
    let posted: Words = posted.iter().map(|(k, v)| (k.clone(), clean(v))).collect();
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    let to = match SendTo::parse(&posted) {
        Ok(to) => to,
        Err(errors) => return page(&visit, status, &posted, Some(&errors)).await,
    };
    let shelf = Shelf::open(visit.pool()).await?;
    let sale = Sale {
        user,
        to,
        shelf,
        pool: visit.pool().clone(),
        queue: Arc::new(jobs.on(visit.shop())),
    };
    let safe = AtomicOptions::new().isolation(Isolation::RepeatableRead);
    let tries = RetryOptions::new(20).atomic(safe);
    let bought = atomic_retry(visit.pool(), tries, move |_tx| {
        let sale = sale.clone();
        Box::pin(async move { sale.run().await })
    });
    match bought.await {
        Ok(Bought::New(id)) => {
            let text = "Thank you! We have your order.";
            Ok(visit.say(Level::Success, text, &format!("/orders/{id}")))
        }
        Ok(Bought::Before(id)) => {
            let text = "You have placed this order already.";
            Ok(visit.say(Level::Info, text, &format!("/orders/{id}")))
        }
        Err(Stop::Changed) => Ok(visit.say(Level::Warning, CHANGED, "/cart")),
        Err(Stop::Price) => {
            let mut errors = FormErrors::default();
            errors.add_non_field("The total has changed. Please look at it again.");
            page(&visit, StatusCode::CONFLICT, &posted, Some(&errors)).await
        }
        Err(busy) if busy.is_transient() => {
            let text = "Many people are buying right now. Please try again.";
            Ok(visit.say(Level::Warning, text, "/checkout"))
        }
        Err(Stop::Store(e)) => Err(e.into()),
        Err(Stop::Queue(e)) => Err(e.into()),
    }
}

enum Bought {
    New(i64),
    /// The same page was sent before: a double click, or the back button.
    Before(i64),
}

/// Why nothing was bought. Everything is as before.
enum Stop {
    /// A product is gone, or fewer are left.
    Changed,
    Price,
    Store(DynModelError),
    Queue(JobError),
}

/// Two buyers of one product: the second starts again.
impl RetryError for Stop {
    fn exec_error(&self) -> Option<&ExecError> {
        match self {
            Self::Store(e) => e.exec_error(),
            Self::Queue(JobError::Store(e)) => Some(e),
            _ => None,
        }
    }
}

impl From<DynModelError> for Stop {
    fn from(e: DynModelError) -> Self {
        Self::Store(e)
    }
}

impl From<ExecError> for Stop {
    fn from(e: ExecError) -> Self {
        Self::Store(e.into())
    }
}

impl From<UnsavedRow> for Stop {
    fn from(e: UnsavedRow) -> Self {
        ExecError::from(e).into()
    }
}

impl From<JobError> for Stop {
    fn from(e: JobError) -> Self {
        Self::Queue(e)
    }
}

#[derive(Clone)]
struct Sale {
    user: i64,
    to: SendTo,
    shelf: Shelf,
    pool: Pool,
    queue: Arc<TenantQueue>,
}

impl Sale {
    async fn run(self) -> Result<Bought, Stop> {
        let pool = &self.pool;
        // Another tab, or the second click, waits here for the first.
        let cart = Cart::objects().where_(Cart::user.eq(ForeignKey::new(self.user)));
        let cart = cart.select_for_update().first(pool).await?;
        let before = Order::objects()
            .where_(Order::user.eq(self.user))
            .where_(Order::checkout_key.eq(self.to.key.clone()));
        if let Some(order) = before.first(pool).await? {
            return Ok(Bought::Before(order.id.require()?));
        }
        let Some(mut cart) = cart else {
            return Err(Stop::Changed);
        };
        let content = self.take_stock(cart.id.require()?).await?;
        if self.to.seen_total.parse::<Decimal>().ok() != Some(content.total) {
            return Err(Stop::Price);
        }
        let key = std::mem::replace(&mut cart.checkout_key, random_alphanum(43));
        let order = self.write(&content, key).await?;
        let lines = CartLine::objects().where_(CartLine::cart.eq(cart.id.require()?));
        lines.delete_on(pool).await?;
        cart.save(pool).await?;
        // It starts after the commit, and never without it.
        let once = Dispatch::now().unique(ConfirmOrder::key(order)?);
        self.queue.enqueue(&ConfirmOrder { order }, once).await?;
        Ok(Bought::New(order))
    }

    /// Takes every line off the stock. `content` sorts by product, so two
    /// sales never wait for each other.
    async fn take_stock(&self, cart: i64) -> Result<Content, Stop> {
        let mut content = cart::content(cart, &self.shelf, &self.pool).await?;
        if content.lines.is_empty() {
            return Err(Stop::Changed);
        }
        content.total = Decimal::ZERO;
        for line in &mut content.lines {
            let id = line.product_id;
            let now = self.shelf.take(id, line.quantity, &self.pool).await?;
            let now = now.ok_or(Stop::Changed)?;
            line.total = now.price * Decimal::from(line.quantity);
            content.total += line.total;
            line.product = Some(now);
        }
        Ok(content)
    }

    async fn write(&self, content: &Content, key: String) -> Result<i64, Stop> {
        let mut order = Order {
            id: Auto::Unset,
            user: ForeignKey::new(self.user),
            checkout_key: key,
            status: OrderStatus::Placed,
            name: self.to.name.clone(),
            address: self.to.address.clone(),
            city: self.to.city.clone(),
            total: content.total,
            placed_at: Auto::Unset,
            confirmed_at: None,
        };
        order.insert(&self.pool).await?;
        let id = order.id.require()?;
        let mut lines: Vec<OrderLine> = content
            .lines
            .iter()
            .filter_map(|l| {
                let product = l.product.as_ref()?;
                Some(OrderLine {
                    id: Auto::Unset,
                    order: ForeignKey::new(id),
                    product: product.id,
                    product_name: product.name.clone(),
                    unit_price: product.price,
                    quantity: l.quantity,
                    line_total: l.total,
                })
            })
            .collect();
        OrderLine::bulk_insert(&mut lines, &self.pool).await?;
        Ok(id)
    }
}
