//! The second service. It knows one thing: what an article costs.

use std::time::Duration;

use axum::extract::Path;
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tracing::Instrument as _;

/// Whose traces it joins. All private networks, because its port is not
/// published. In a real service name only your own callers.
pub const CALLERS: [&str; 4] = [
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
];

#[derive(Serialize, Deserialize)]
pub struct Price {
    pub article: i64,
    pub cents: i64,
}

/// # Errors
/// The address is taken, or the server fails.
pub async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let addr = std::env::var("PRICES_BIND").unwrap_or_else(|_| "127.0.0.1:8081".into());
    // Served without `Cli`, so nobody else gives its routes to the telemetry.
    let app = rustango_telemetry::trace(Router::new().route("/prices/{article}", get(price)))
        .route("/health", get(|| async { "ok" }));
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(%addr, "the price service is ready");
    rustango::server::shutdown::serve_until_drained(listener, app, Duration::from_secs(5)).await?;
    Ok(())
}

async fn price(Path(article): Path<i64>) -> Json<Price> {
    let cents = work_out(article)
        .instrument(tracing::info_span!("work_out_price"))
        .await;
    Json(Price { article, cents })
}

/// Stands in for real work.
async fn work_out(article: i64) -> i64 {
    tokio::time::sleep(Duration::from_millis(40)).await;
    100 + article.rem_euclid(25) * 37
}
