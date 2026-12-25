//! Sends the traces, metrics and logs of a [rustango](https://docs.rs/rustango)
//! app to an OpenTelemetry collector.
//!
//! ```no_run
//! # fn my_routes() -> axum::Router { axum::Router::new() }
//! #[rustango::main(logging = false)]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let _telemetry = rustango_telemetry::init()?;
//!     rustango::manage::Cli::new()
//!         .with_settings_from_env()
//!         .api(my_routes())
//!         .run()
//!         .await
//! }
//! ```
//!
//! That is all: requests, queries, jobs, the scheduler, cache calls, files, mails
//! and sign-ins have a span each. Set `OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318` and
//! `OTEL_SERVICE_NAME=shop` to switch it on. Without an address the logs work
//! and nothing is sent.
//!
//! The guide: <https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md>

mod console;
mod error;
mod export;
mod layer;
mod log_ids;
mod observer;
mod queries;
mod request;
mod resource;
mod setup;
mod statement;
mod target;
mod wrap;

pub use error::Error;
pub use layer::trace;
pub use queries::{in_request, record_db_error};
pub use rustango::middleware::access_log::TenantField;
pub use setup::{Setup, Telemetry};
pub use wrap::*;

/// Set up the logs and the export with the default options. Call it once,
/// before anything else logs, and keep the value until the app is done.
///
/// # Errors
/// See [`Error`]. With no collector address it is not an error: the logs work
/// and nothing is sent.
pub fn init() -> Result<Telemetry, Error> {
    Setup::new().init()
}

/// Write the current trace into the headers of a call to another service, so
/// its spans join this trace. Do it only for services you trust with the trace
/// id: nothing is added to a call on its own.
pub fn inject(headers: &mut axum::http::HeaderMap) {
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject(&mut opentelemetry_http::HeaderInjector(headers));
    });
}
