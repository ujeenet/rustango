//! `rustango::server` — the builder behind `manage runserver`.
//!
//! Owns every line of boilerplate that's identical across tenancy
//! apps: connect to `DATABASE_URL`, build `TenantPools`, mount the
//! resolver chain, host-dispatch apex → operator console / subdomain
//! → tenant admin + user routes, bind + serve.
//!
//! The single-pool `AppBuilder` is available without `tenancy`; the
//! multi-tenant `Builder` needs it.
//!
//! ```ignore
//! use rustango::server::Builder;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     tracing_subscriber::fmt().init();
//!     Builder::from_env().await?
//!         .admin_show_only(["author", "post"])
//!         .api(my_app::urls::api())
//!         .seed_with(|pools, registry, registry_url| async move {
//!             my_app::seed::run(&pools, &registry, &registry_url).await
//!         })
//!         .await?
//!         .serve("0.0.0.0:8080").await
//! }
//! ```

#[cfg(feature = "_axum")]
use std::io;
#[cfg(feature = "_axum")]
use std::net::SocketAddr;
#[cfg(feature = "_axum")]
use tokio::net::{TcpListener, TcpSocket};

#[cfg(feature = "runserver")]
mod app;
// `server::Builder` is generic over `DB: TenantDb` — the
// PG-specific bits (`from_env`, `PgPool::connect`) live behind their
// own `#[cfg(feature = "postgres")]` inside `mod builder`. The rest
// of the assembly (`from_pool`, `migrate`, `serve`) speaks the
// erased `rustango::sql::Pool`, so sqlite + mysql tenancy apps can
// reach it without an extra adapter.
#[cfg(feature = "tenancy")]
mod builder;

#[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
pub use crate::panic_guard::catch_panics;
#[cfg(feature = "runserver")]
pub use app::AppBuilder;
#[cfg(all(test, feature = "tenancy", feature = "sqlite", feature = "manage"))]
pub(crate) use builder::resolver_tests;
#[cfg(feature = "tenancy")]
pub use builder::{ApiRouter, Builder};
#[cfg(all(feature = "tenancy", feature = "manage"))]
pub(crate) use builder::{FleetBoot, TenantTasksFn};

#[cfg(any(
    feature = "config",
    feature = "admin",
    feature = "tenancy",
    feature = "_http_layers"
))]
pub(crate) mod docs_link;
#[cfg(feature = "_http_layers")]
pub(crate) use docs_link::VERSION_DOCS_URL;
#[cfg(any(
    feature = "config",
    feature = "admin",
    feature = "tenancy",
    feature = "_http_layers"
))]
pub use docs_link::{DocsLink, DocsLinkError};

#[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
pub(crate) mod pool_fit;

/// Graceful-shutdown signal handling — SIGINT **and** SIGTERM in one place,
/// so no serve path handles only half of them. See
/// [`shutdown::shutdown_signal`].
pub mod shutdown;

/// Bind `addr`; a failure names the knob the address came from.
#[cfg(feature = "_axum")]
pub(crate) async fn bind(
    addr: &str,
    from: shutdown::AddrFrom,
) -> Result<(TcpListener, SocketAddr), shutdown::BindError> {
    let fail = |source| shutdown::BindError {
        addr: addr.to_owned(),
        from,
        source,
    };
    let listener = listen(addr).await.map_err(fail)?;
    let bound = listener.local_addr().map_err(fail)?;
    Ok((listener, bound))
}

/// Clients that may wait to be accepted; the system may allow fewer.
#[cfg(feature = "_axum")]
const BACKLOG: u32 = 4096;

/// `TcpListener::bind` with room for [`BACKLOG`] clients. Its own 128 are full
/// when many connect at once, and a client turned away waits a second.
#[cfg(feature = "_axum")]
async fn listen(addr: &str) -> io::Result<TcpListener> {
    let open = |addr: SocketAddr| {
        let socket = if addr.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        // On Windows it would let another program take the port.
        #[cfg(not(windows))]
        socket.set_reuseaddr(true)?;
        socket.bind(addr)?;
        socket.listen(BACKLOG)
    };
    let mut failed = None;
    for addr in tokio::net::lookup_host(addr).await? {
        match open(addr) {
            Ok(listener) => return Ok(listener),
            Err(e) => failed = Some(e),
        }
    }
    Err(failed.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "could not resolve to any address",
        )
    }))
}

/// Bind `addr` and log where the server listens: every serve path binds
/// here, so none starts silently. `apex` adds the operator console URL.
///
/// # Errors
/// [`shutdown::BindError`], which names the address and how to change it.
#[cfg_attr(not(any(feature = "manage", feature = "tenancy")), allow(dead_code))]
#[cfg(feature = "_axum")]
pub(crate) async fn bind_announced(
    addr: &str,
    apex: Option<&str>,
    from: shutdown::AddrFrom,
) -> Result<TcpListener, shutdown::BindError> {
    let (listener, bound) = bind(addr, from).await?;
    match apex {
        Some(apex) => tracing::info!(
            target: "rustango::server",
            addr = %bound,
            "listening on http://{bound}; operator console at http://{apex}:{}/",
            bound.port()
        ),
        None => {
            tracing::info!(target: "rustango::server", addr = %bound, "listening on http://{bound}");
        }
    }
    // Every serve path binds here, after the app and its shared cache are set up;
    // the boot warning lives here, not in the leaf `shutdown`, which may not see cache.
    #[cfg(feature = "cache")]
    crate::cache::warn_weak_stores();
    Ok(listener)
}

/// First-run welcome page — confidence signal that rustango is wired up.
/// Mount under `/` while bootstrapping; replace once you have content.
/// See [`welcome::welcome_router`].
#[cfg(feature = "_http_layers")]
pub mod welcome;

/// Refuse to start with a sealed field and no key: its first write would
/// panic. Every server and worker start calls it.
#[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
pub(crate) fn refuse_unsealed_key() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(feature = "casts")]
    if let Some(problem) = crate::orm::casts::sealed_key_problem() {
        return Err(problem.into());
    }
    Ok(())
}
