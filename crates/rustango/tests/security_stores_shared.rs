//! With a shared cache installed, the default lockout and login limits
//! count in it and boot names no per-process store, and two tenants on it
//! never share a lock or a limit. Own binary: it sets the process-wide
//! shared cache, so one test runs every check.

#![cfg(all(
    feature = "admin",
    feature = "sqlite",
    feature = "runtime",
    feature = "testkit"
))]

use std::sync::Arc;
use std::time::Duration;

use rustango::auth::{account_lockout, login_throttle};
use rustango::cache::DatabaseCache;
use rustango::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt};
use rustango::testkit::CaptureWriter;

#[tokio::test]
async fn the_shared_cache_backs_the_stores_and_boot_stays_quiet() {
    let pool = rustango::sql::Pool::connect("sqlite::memory:")
        .await
        .unwrap();
    let cache = DatabaseCache::new(pool, "rustango_cache");
    cache.ensure_table().await.unwrap();
    assert!(rustango::cache::configure_shared(Arc::new(cache)));

    assert!(!account_lockout::shared().is_process_local());
    assert!(!login_throttle::shared().is_process_local());

    let log = CaptureWriter::default();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.clone())
        .finish();
    tracing::subscriber::with_default(sub, || {
        let _app: axum::Router =
            axum::Router::new().rate_limit(RateLimitLayer::global(5, Duration::from_secs(60)));
        rustango::cache::warn_weak_stores();
    });
    let out = log.contents();
    assert!(!out.contains("counts in this process"), "{out}");

    #[cfg(feature = "tenancy")]
    {
        tenants::a_lock_in_one_tenant_leaves_another_open().await;
        tenants::a_spent_limit_in_one_tenant_leaves_another_open().await;
    }
}

#[cfg(feature = "tenancy")]
mod tenants {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use rustango::auth::account_lockout::UserAccount;
    use rustango::auth::login_throttle::{ClientIp, LoginScope};
    use rustango::auth::{Principal, UserId};
    use rustango::core::tenant::TenantSlug;
    use rustango::middleware::rate_limit::KeyBy;
    use tower::ServiceExt as _;

    fn a() -> TenantSlug {
        TenantSlug::new(1, "shared-a")
    }

    fn b() -> TenantSlug {
        TenantSlug::new(2, "shared-b")
    }

    /// The same name and the same user id lock in one tenant only.
    pub(super) async fn a_lock_in_one_tenant_leaves_another_open() {
        let gate = login_throttle::shared();
        let (in_a, in_b) = (LoginScope::Tenant(a()), LoginScope::Tenant(b()));
        let none = ClientIp::default();
        for _ in 0..account_lockout::DEFAULT_MAX_ATTEMPTS {
            gate.begin(&in_a, &none, "alice")
                .await
                .unwrap()
                .failed()
                .await;
        }
        assert!(gate.begin(&in_a, &none, "alice").await.is_err(), "A locks");
        let open = gate.begin(&in_b, &none, "alice").await;
        open.expect("B shares A's lock").prompted().await;

        let lockout = account_lockout::shared();
        let user = |t| UserAccount::Tenant(t, UserId::new(5));
        for _ in 0..account_lockout::DEFAULT_MAX_ATTEMPTS {
            lockout.record_failure_for(&user(a())).await;
        }
        assert!(lockout.is_locked_for(&user(a())).await);
        assert!(
            !lockout.is_locked_for(&user(b())).await,
            "B shares A's lock"
        );
    }

    /// `KeyBy::Tenant` and `KeyBy::User` count each tenant apart on the shared cache.
    pub(super) async fn a_spent_limit_in_one_tenant_leaves_another_open() {
        for key_by in [KeyBy::Tenant, KeyBy::User] {
            let app: axum::Router = axum::Router::new()
                .route("/", axum::routing::get(|| async { "ok" }))
                .rate_limit(RateLimitLayer::keyed(
                    key_by.clone(),
                    1,
                    Duration::from_secs(60),
                ))
                .layer(axum::middleware::from_fn(
                    |mut req: Request<Body>, next: axum::middleware::Next| async move {
                        let t = if req.headers().contains_key("x-b") {
                            b()
                        } else {
                            a()
                        };
                        // A bearer layer's work: a user bound to its tenant.
                        let p = Principal::user(UserId::new(5)).tenant(t.clone());
                        req.extensions_mut().insert(p);
                        req.extensions_mut()
                            .insert(rustango::core::tenant::RequestTenant::Tenant(t));
                        next.run(req).await
                    },
                ));
            let hit = |b: bool| {
                let app = app.clone();
                async move {
                    let mut req = Request::get("/");
                    if b {
                        req = req.header("x-b", "1");
                    }
                    app.oneshot(req.body(Body::empty()).unwrap())
                        .await
                        .unwrap()
                        .status()
                        .as_u16()
                }
            };
            assert_eq!(hit(false).await, 200, "{key_by:?}");
            assert_eq!(hit(false).await, 429, "{key_by:?}");
            assert_eq!(hit(true).await, 200, "{key_by:?}: B shares A's limit");
        }
    }
}
