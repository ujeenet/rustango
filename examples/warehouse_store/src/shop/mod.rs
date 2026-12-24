//! The pages of the shop that everybody can see.

mod account;
mod cart;
mod catalog;
mod checkout;
mod orders;
mod visit;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::routing::{get, post};
use axum::{Extension, Router};
use rustango::auth::session_store::{SessionLayer, SessionStore};
use rustango::cache::FileCache;
use rustango::http::urls::register_querystring_filter;
use rustango::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt as _};
use rustango::templates::extensions::html_tera_from_glob;

/// How long a guest's cart is remembered.
const GUEST: Duration = Duration::from_secs(14 * 24 * 3600);

/// # Errors
/// A template that does not parse.
pub fn pages() -> Result<Router, Box<dyn std::error::Error>> {
    let mut tera = html_tera_from_glob("templates/**/*.html")?;
    register_querystring_filter(&mut tera);
    let tera = Arc::new(tera);
    // Files outlive a restart. Several servers need a cache they share.
    let store = SessionStore::new(Arc::new(FileCache::new(PathBuf::from("var/sessions"))));
    let mut sessions = SessionLayer::new(store.ttl(GUEST)).cookie_name("shop_session");
    if !rustango::auth::signed_cookie::secure_cookies() {
        sessions = sessions.allow_insecure_for_dev();
    }
    let sign_up = Router::new()
        .route("/account/signup", post(account::sign_up))
        .rate_limit(RateLimitLayer::per_ip(20, Duration::from_secs(600)));
    Ok(Router::new()
        .route("/", get(catalog::list))
        .route("/product/{id}", get(catalog::show))
        .route("/product/{id}/review", post(catalog::review))
        .route("/cart", get(cart::show))
        .route("/cart/add", post(cart::add))
        .route("/cart/update", post(cart::update))
        .route("/checkout", get(checkout::ask).post(checkout::buy))
        .route("/orders", get(orders::list))
        .route("/orders/{id}", get(orders::show))
        .route(
            "/account/login",
            get(account::ask_login).post(account::login),
        )
        .route("/account/signup", get(account::ask_sign_up))
        .route("/account/logout", post(account::logout))
        .merge(sign_up)
        .layer(sessions)
        .layer(Extension(tera)))
}
