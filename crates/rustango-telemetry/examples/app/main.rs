//! A small app whose requests go to an OpenTelemetry collector.
//! `README.md` beside this file has the commands; `docs/telemetry.md` quotes it.

use std::time::Duration;

use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use rustango::manage::Cli;
use tracing::Instrument as _;

fn api() -> Router {
    Router::new()
        .route("/posts/{id}", get(show_post))
        .route("/broken", get(broken))
}

async fn show_post(Path(id): Path<u32>) -> String {
    let title = load_title(id)
        .instrument(tracing::info_span!("load_title", post = id))
        .await;
    format!("{title}\n")
}

/// Stands in for a database query.
async fn load_title(id: u32) -> String {
    tokio::time::sleep(Duration::from_millis(20)).await;
    format!("Post number {id}")
}

async fn broken() -> StatusCode {
    tracing::error!("the shelf is empty");
    StatusCode::INTERNAL_SERVER_ERROR
}

#[rustango::main(logging = false)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("DATABASE_URL").is_none() {
        std::env::set_var("DATABASE_URL", "sqlite://telemetry-demo.db?mode=rwc");
    }
    let _telemetry = rustango_telemetry::init()?;
    Cli::new()
        .with_settings_from_env()
        .api(rustango_telemetry::trace(api()))
        .run()
        .await
}
