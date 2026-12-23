//! The routes. Every tenant has the same ones.

use axum::routing::get;
use axum::Router;

use crate::views::{self, Site};

/// # Errors
/// A template that does not load.
pub fn api() -> Result<Router, Box<dyn std::error::Error>> {
    Ok(Router::new()
        .route("/", get(views::start))
        .route("/articles/{id}", get(views::article))
        .route("/n-plus-one", get(views::n_plus_one))
        .route("/one-query", get(views::one_query))
        .route("/report", get(views::report))
        .route("/broken", get(views::broken))
        .route("/price/{id}", get(views::price))
        .route(
            "/newsletter",
            get(views::newsletter).post(views::send_newsletter),
        )
        .with_state(Site::new()?))
}
