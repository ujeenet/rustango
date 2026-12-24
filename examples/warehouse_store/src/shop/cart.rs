//! The cart. A shopper's belongs to the user, a guest's to the session.

use std::collections::HashMap;

use axum::extract::Form;
use axum::response::Response;
use rust_decimal::Decimal;
use rustango::crypto::random::random_alphanum;
use rustango::forms::Form as _;
use rustango::http::messages::Level;
use rustango::prelude::*;
use rustango::sql::{atomic, ExecError, ForeignKey, Pool};
use rustango::templates::tera::Context;
use rustango::Form;
use rustango_dynmodels::DynModelError;
use serde::Serialize;

use super::visit::{Oops, Visit};
use crate::models::{Cart, CartLine};
use crate::tables::{Product, Shelf};

const MAX_LINES: i64 = 50;
pub const MAX_PIECES: i64 = 99;
/// Where the session keeps a guest's cart.
const TOKEN: &str = "cart";

/// One line, with the product as it is now.
#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub product_id: i64,
    pub quantity: i64,
    /// `None` when it is no longer sold.
    pub product: Option<Product>,
    pub total: Decimal,
    /// Fewer are left than wanted.
    pub short: bool,
}

/// What is in the cart, and what it costs now.
#[derive(Debug, Default, Serialize)]
pub struct Content {
    pub lines: Vec<Line>,
    pub total: Decimal,
    /// Every line can be bought.
    pub ready: bool,
}

/// The visitor's cart, if there is one.
pub async fn find(visit: &Visit) -> Result<Option<Cart>, ExecError> {
    let carts = Cart::objects();
    let carts = match (visit.user_id(), visit.session.get::<String>(TOKEN)) {
        (Some(user), _) => carts.where_(Cart::user.eq(ForeignKey::new(user))),
        (None, Some(token)) => carts
            .where_(Cart::token.eq(token))
            .where_(Cart::user.is_null()),
        (None, None) => return Ok(None),
    };
    carts.first(visit.pool()).await
}

async fn find_or_make(visit: &Visit) -> Result<Cart, ExecError> {
    if let Some(cart) = find(visit).await? {
        return Ok(cart);
    }
    let user = visit.user_id();
    let token = random_alphanum(43);
    if user.is_none() {
        visit.session.set(TOKEN, &token);
    }
    let same = match user {
        Some(user) => Cart::objects().where_(Cart::user.eq(ForeignKey::new(user))),
        None => Cart::objects().where_(Cart::token.eq(token.clone())),
    };
    let new = move |pool: Pool| async move {
        let mut cart = Cart {
            id: Auto::Unset,
            user: user.map(ForeignKey::new),
            token,
            checkout_key: random_alphanum(43),
            updated_at: Auto::Unset,
        };
        cart.insert(&pool).await?;
        Ok(cart)
    };
    Ok(same.get_or_create(new, visit.pool()).await?.0)
}

/// How many pieces are in the cart, for the top of every page.
pub async fn pieces(visit: &Visit) -> Result<i64, ExecError> {
    let Some(cart) = find(visit).await? else {
        return Ok(0);
    };
    let lines = CartLine::objects().where_(CartLine::cart.eq(cart.id.require()?));
    Ok(lines
        .sum::<i64>("quantity", visit.pool())
        .await?
        .unwrap_or(0))
}

/// The lines of `cart`, by product, with today's prices.
pub async fn content(cart: i64, shelf: &Shelf, pool: &Pool) -> Result<Content, DynModelError> {
    let rows = CartLine::objects().where_(CartLine::cart.eq(cart));
    let rows = rows.order_by(&[("product", false)]).fetch(pool).await?;
    let mut all = Content {
        ready: !rows.is_empty(),
        ..Content::default()
    };
    for row in rows {
        let product = shelf.get(row.product, pool).await?.filter(|p| p.on_sale);
        let total = product
            .as_ref()
            .map_or(Decimal::ZERO, |p| p.price * Decimal::from(row.quantity));
        let short = product.as_ref().is_some_and(|p| p.stock < row.quantity);
        all.ready &= product.is_some() && !short;
        all.total += total;
        all.lines.push(Line {
            product_id: row.product,
            quantity: row.quantity,
            product,
            total,
            short,
        });
    }
    Ok(all)
}

/// `GET /cart`
pub async fn show(visit: Visit) -> Result<Response, Oops> {
    let shelf = Shelf::open(visit.pool()).await?;
    let content = match find(&visit).await? {
        Some(cart) => content(cart.id.require()?, &shelf, visit.pool()).await?,
        None => Content::default(),
    };
    let mut ctx = Context::new();
    ctx.insert("cart", &content);
    ctx.insert("max_pieces", &MAX_PIECES);
    visit.page("cart.html", ctx).await
}

#[derive(Form, Debug)]
pub struct Wanted {
    #[form(min = 1)]
    product: i64,
    /// `0` takes the line out.
    #[form(min = 0, max = 99)]
    quantity: i64,
}

const HOW_MANY: &str = "Please choose a number from 1 to 99.";

/// `POST /cart/add`: that many more.
pub async fn add(
    visit: Visit,
    Form(posted): Form<HashMap<String, String>>,
) -> Result<Response, Oops> {
    let Some(want) = Wanted::parse(&posted).ok().filter(|w| w.quantity > 0) else {
        return Ok(visit.say(Level::Error, HOW_MANY, "/cart"));
    };
    let shelf = Shelf::open(visit.pool()).await?;
    let product = shelf.get(want.product, visit.pool()).await?;
    let Some(product) = product.filter(|p| p.on_sale) else {
        return Ok(visit.say(Level::Error, "We no longer sell this product.", "/"));
    };
    let cart = find_or_make(&visit).await?.id.require()?;
    if !put(cart, want.product, want.quantity, true, visit.pool()).await? {
        return Ok(visit.say(Level::Error, "Your cart is full.", "/cart"));
    }
    let text = format!("{} is in your cart.", product.name);
    Ok(visit.say(Level::Success, &text, "/cart"))
}

/// `POST /cart/update`: exactly that many.
pub async fn update(
    visit: Visit,
    Form(posted): Form<HashMap<String, String>>,
) -> Result<Response, Oops> {
    let Ok(want) = Wanted::parse(&posted) else {
        return Ok(visit.say(Level::Error, HOW_MANY, "/cart"));
    };
    let Some(cart) = find(&visit).await? else {
        return Ok(Visit::go("/cart"));
    };
    let cart = cart.id.require()?;
    if want.quantity == 0 {
        CartLine::objects()
            .where_(CartLine::cart.eq(cart))
            .where_(CartLine::product.eq(want.product))
            .delete_on(visit.pool())
            .await?;
    } else {
        put(cart, want.product, want.quantity, false, visit.pool()).await?;
    }
    Ok(Visit::go("/cart"))
}

/// Sets the line of `product`, or adds to it. A lock on the cart keeps two
/// tabs apart. `false` when the cart takes no more lines.
async fn put(
    cart: i64,
    product: i64,
    quantity: i64,
    more: bool,
    pool: &Pool,
) -> Result<bool, ExecError> {
    let p = pool.clone();
    atomic(pool, move |_tx| {
        Box::pin(async move {
            let lock = Cart::objects()
                .where_(Cart::id.eq(cart))
                .select_for_update();
            if lock.first(&p).await?.is_none() {
                return Ok(false);
            }
            let lines = CartLine::objects().where_(CartLine::cart.eq(cart));
            let old = lines.clone().where_(CartLine::product.eq(product));
            match old.first(&p).await? {
                Some(mut line) => {
                    let before = if more { line.quantity } else { 0 };
                    line.quantity = (before + quantity).min(MAX_PIECES);
                    line.save(&p).await?;
                }
                // Only `add` makes lines: an old tab must not bring one back.
                None if !more => {}
                None => {
                    if lines.count(&p).await? >= MAX_LINES {
                        return Ok(false);
                    }
                    let mut line = CartLine {
                        id: Auto::Unset,
                        cart: ForeignKey::new(cart),
                        product,
                        quantity,
                    };
                    line.insert(&p).await?;
                }
            }
            Ok(true)
        })
    })
    .await
}

/// After a login: what the guest chose goes into the shopper's own cart.
pub async fn take_along(visit: &mut Visit, user: rustango::auth::User) -> Result<(), ExecError> {
    let guest = match visit.user {
        None => find(visit).await?,
        Some(_) => None,
    };
    visit.session.remove(TOKEN);
    visit.user = Some(user);
    let Some(guest) = guest else {
        return Ok(());
    };
    let from = guest.id.require()?;
    let lines = CartLine::objects().where_(CartLine::cart.eq(from));
    let lines = lines.fetch(visit.pool()).await?;
    if !lines.is_empty() {
        let own = find_or_make(visit).await?.id.require()?;
        for line in lines {
            put(own, line.product, line.quantity, true, visit.pool()).await?;
        }
    }
    let old = Cart::objects().where_(Cart::id.eq(from));
    old.delete_on(visit.pool()).await?;
    Ok(())
}
