//! Multi-tenant commerce platform — the soak-test application.
//!
//! Twin of `platform_commerce`, which is this app without `.tenancy()`.
//! Generated with:
//!
//! ```text
//! cargo rustango new platform_commerce_saas --template tenant \
//!     --backend postgres --features cache-redis,cache-page \
//!     --rustango-path ../..
//! ```
//!
//! Every backend feature is present in `Cargo.toml`; `--backend` only
//! chose which is `default`. Postgres tenants use **schema mode**;
//! MySQL and SQLite must use **database mode**, because `SET
//! search_path` has no equivalent there.

// `commerce` comes from the library target (src/lib.rs) so the
// worker binary can reach the same job types this binary uses.
// `urls`/`views` are server-only.
use platform_commerce_saas::commerce;
use platform_commerce_saas::Db;

mod urls;
mod views;

use rustango::sql::Pool;
use rustango::tenancy::{HeaderResolver, RouteConfig};

fn fail_ratio_pct() -> u8 {
    std::env::var("SOAK_FAIL_RATIO_PCT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2)
}

/// Is this process about to serve HTTP, or run a CLI verb?
///
/// `Cli::run()` dispatches on argv: no args (or `runserver`) serves,
/// anything else is a management command. Settings, the page cache (which
/// pings Redis) and the pools are for serving; a verb such as `migrate`
/// on a fresh project must not need them.
fn will_serve() -> bool {
    match std::env::args().nth(1) {
        None => true,
        Some(a) => a == "runserver" || a == "run-server",
    }
}

// The `mimalloc` feature (on by default) swaps in a faster allocator.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// `init()` below sets up the logs. Without `OTEL_EXPORTER_OTLP_ENDPOINT` it
// sends nothing.
#[rustango::main(logging = false)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    let _telemetry = rustango_telemetry::init()?;

    let url = rustango::env::database_url_from_env()
        .map_err(|e| format!("{e}. Set it in your shell, or copy '.env.example' to '.env'."))?;

    // Management verbs (`migrate`, `create-tenant`, …) take the plain
    // path: no workers, nothing that reads a table that may not exist yet.
    if !will_serve() {
        return rustango::manage::Cli::new()
            .tenancy()
            .routes(RouteConfig::legacy())
            .run()
            .await;
    }

    // `config/default.toml`, then `config/<RUSTANGO_ENV>_settings.toml`,
    // then `RUSTANGO__*` env overrides. Loaded here rather than left to
    // `Cli::with_settings_from_env()` because the page cache is built
    // from the same `Settings`, and loading twice could disagree.
    //
    // Nothing read these files before: they shipped with every generated
    // project and were inert, which is worse than not shipping them.
    let settings = rustango::config::Settings::load_from_env()
        .map_err(|e| -> Box<dyn std::error::Error> { format!("loading config: {e}").into() })?;

    // The shared page cache. `from_settings_async`, not `from_settings`:
    // the sync one panics for `backend = "redis"` because `RedisCache`
    // pings the server on construction (#1400). An unreachable Redis is
    // a boot failure by design — six instances silently each keeping
    // their own in-memory cache is not a working page cache.
    let cache = rustango::cache::from_settings_async(&settings.cache)
        .await
        .map_err(|e| -> Box<dyn std::error::Error> {
            format!("building the page cache: {e}").into()
        })?;

    // The registry, for the one `_soak` handler that edits an `Org`.
    let typed = rustango::sql::DbPool::<Db>::connect(&url).await?;
    let registry = Pool::from(typed);

    // The framework runs one worker set for every active tenant: a tenant
    // provisioned later gets workers without a restart, a deactivated one
    // stops. `Cli::tenant_jobs` starts it once the fleet is migrated.
    let jobs = commerce::job_pool::tenant_jobs().await;
    let pool_cfg = platform_commerce_saas::pool_config_from_env();

    tracing::info!(
        fail_ratio_pct = fail_ratio_pct(),
        "platform_commerce_saas starting"
    );

    rustango::manage::Cli::new()
        .tenancy()
        // Moves the operator console and the tenant admin off `/admin`,
        // `/login`, `/logout`, `/change-password`, `/_static` and
        // `/_brand` — all six of which a storefront wants. Under
        // `legacy()` the console's `/__admin` coincides with the prefix
        // the framework claims unconditionally, so this costs one
        // namespace rather than two.
        .routes(RouteConfig::legacy())
        // The server's tenant pools take the deployment's sizing.
        .with_tenant_pools(pool_cfg.clone())
        // The console's New tenant page and its purge runs.
        .with_tenant_provisioning("migrations")
        .tenant_jobs(jobs)
        // On a host that names no tenant, `X-Org` may pick one of these two.
        .tenant_header(HeaderResolver::default().allow_only(["t01", "t02"]))
        // Item 5 of the review: the config tiers now actually drive the
        // server (bind, security headers, CORS, body limit).
        .with_settings(&settings)
        // For every route, the framework's sign-in pages included: a layer
        // on the api router would leave those with the proxy's address.
        .with_trusted_proxies(platform_commerce_saas::commerce::urls::trusted_proxies())?
        .api(rustango_telemetry::trace(urls::api(
            fail_ratio_pct(),
            pool_cfg.clone(),
            cache,
            registry.clone(),
        )))
        .with_health()
        .run()
        .await
}
