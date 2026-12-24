//! Commerce routes, multi-tenant.
//!
//! **Near-twin** of `platform_commerce/src/commerce/urls.rs`. Three
//! differences, and they are the whole difference between a
//! single-tenant and a multi-tenant rustango app:
//!
//! 1. `.tenant_router(prefix)` replaces `.router(prefix, pool)` —
//!    the ViewSet resolves the tenant's pool per request instead of
//!    closing over one.
//! 2. The hand-written handlers take `Tenant<crate::Db>` and read
//!    `t.pool()` / `t.org.slug` rather than carrying a pool and a fixed
//!    slug in state.
//! 3. The ViewSets and hand-written writes need a Bearer token from
//!    `/api/auth/login`, and each checks its model's codenames. The single-tenant twin has no API
//!    sign-in yet, so its ViewSets stay open.
//!
//! Everything else — models, serializers, jobs, the URL map — is byte
//! for byte the same file as the single-tenant app. `/shop` stays
//! anonymous: it is the page-cached storefront.
//!
//! On a tenant host the framework claims `/admin`, `/login`, `/logout`,
//! `/change-password`, `/_static/*` and `/_brand/*` ahead of this
//! router. `main.rs` calls `RouteConfig::legacy()` to move all of them
//! under `__`, which is what lets a storefront own `/login`.

use std::sync::Arc;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use rustango::api::viewset::ViewSet;
use rustango::auth::permissions::has_perm;
use rustango::auth::principal::AuthenticatedUser;
use rustango::core::tenant::Org;
use rustango::core::Model as _;
use rustango::http::api_errors::ApiError;
use rustango::jobs::{Dispatch, JobSink as _, QueueName, TenantJobs};
use rustango::middleware::idempotency::{IdempotencyLayer, IdempotencyRouterExt as _};
use rustango::middleware::ip_filter::{IpFilterLayer, IpFilterRouterExt as _};
use rustango::middleware::real_ip::RealIpRouterExt as _;
use rustango::sql::UpdaterPool as _;
use rustango::templates::views::{CreateView, DeleteView, DetailView, ListView, UpdateView};
use rustango::tenancy::auth_routes::{require_bearer, Config as JwtConfig, JwtAuth};
use rustango::tenancy::extractors::{SessionUser, Tenant, TenantContext, TenantRejection};
use rustango::tenancy::TenancyError;
use rustango::RustangoError;

use super::jobs::{self, FlakyPaymentCapture, OrderConfirmation, SlowProbe};
use super::ledger;
use super::models::{Customer, GiftCard, InventoryItem, Order, OrderLine, Product, Promotion};
use super::probes::{self, ProbeResult};
use super::serializers::{CustomerSerializer, OrderSerializer, ProductSerializer};
use super::views;

/// Shared by the hand-written handlers.
///
/// No pool and no slug here, unlike the single-tenant twin: both come
/// from the request's `Tenant` extractor, and jobs from `Extension<TenantJobs>`.
#[derive(Clone)]
pub struct AppState {
    pub fail_ratio_pct: u8,
    /// The **registry**, not a tenant's database — `Org` lives there and
    /// the `Tenant` extractor does not expose it. The only handler that
    /// uses it is the gated `_soak` one below.
    pub registry: rustango::sql::Pool,
    /// Reported on `/_soak/info` so the driver can assert the process
    /// actually applied the deployment's sizing rather than silently
    /// falling back to the defaults (#1456).
    pub pool_cfg: rustango::tenancy::TenantPoolsConfig,
}

#[must_use]
pub fn api(
    fail_ratio_pct: u8,
    pool_cfg: rustango::tenancy::TenantPoolsConfig,
    cache: rustango::cache::BoxedCache,
    registry: rustango::sql::Pool,
) -> Router<()> {
    let state = AppState {
        fail_ratio_pct,
        pool_cfg,
        registry,
    };

    let auth = jwt_auth();
    Router::new()
        .merge(rest_api(&auth).with_state(()))
        .merge(promotion_pages(&auth))
        .merge(order_actions(&auth))
        .merge(payments(&auth, cache.clone()))
        .merge(account())
        .merge(storefront(cache))
        .route("/_soak/info", get(soak_info))
        .route("/_soak/jobs", get(soak_jobs))
        .route(
            "/_soak/jobs/ledger",
            get(
                |t: Tenant<crate::Db>, Query(q): Query<ledger::Since>| async move {
                    ledger::ledger(t.pool(), q).await
                },
            ),
        )
        .route("/_soak/jobs/verify", post(verify_orders))
        .route(
            "/_soak/jobs/runs",
            post(
                |t: Tenant<crate::Db>, Json(b): Json<ledger::Ids>| async move {
                    ledger::last_runs(t.pool(), b).await
                },
            ),
        )
        .route("/_soak/jobs/slow", post(slow_jobs))
        .route("/_soak/tenants/{slug}/active", post(soak_set_tenant_active))
        .route(
            "/_soak/tenants/{slug}/jobs",
            get(soak_tenant_pending).post(soak_tenant_dispatch),
        )
        .merge(probe_routes())
        .with_state(state)
        // Login, refresh, logout and `me` over JWT, on every tenant.
        .merge(auth.router())
        .real_ip(real_ip_layer())
}

/// One `JwtAuth` for the process: a second one would keep its own
/// revocation list, and a logout through it would not stick (#1190).
fn jwt_auth() -> JwtAuth {
    JwtAuth::new(JwtConfig::default())
}

/// The ViewSets: a Bearer token from `auth`'s login first (401 without
/// one), then the model's codenames (403 without them).
#[must_use]
pub fn rest_api(auth: &JwtAuth) -> Router<()> {
    Router::new()
        .merge(products())
        .merge(orders())
        .merge(orders_raw())
        .merge(order_lines())
        .merge(customers())
        .merge(inventory())
        .merge(promotions())
        .merge(gift_cards())
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            require_bearer,
        ))
}

/// Hand-written order writes: a Bearer token, as the ViewSets, and the
/// order change codename, checked in the handler.
#[must_use]
pub fn order_actions(auth: &JwtAuth) -> Router<AppState> {
    Router::new()
        .route("/api/v1/orders/{id}/confirm", post(confirm_order))
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            require_bearer,
        ))
}

/// Promotions over the API. The global scope hides `visible = false`
/// rows from list, detail, update and delete (#1746).
fn promotions() -> Router {
    ViewSet::for_model(
        Promotion::SCHEMA,
        &[
            "id",
            "code",
            "label",
            "amount_cents",
            "visible",
            "deleted_at",
        ],
    )
    .permissions_for_model::<Promotion>()
    .filter_fields(&["code", "visible"])
    .search_fields(&["code"])
    .limit_offset_pagination()
    .tenant_router("/api/v1/promotions")
}

/// The card code is the primary key, and a create keeps it (#1671).
fn gift_cards() -> Router {
    ViewSet::for_model(GiftCard::SCHEMA, &["code", "balance_cents"])
        .permissions_for_model::<GiftCard>()
        .tenant_router("/api/v1/gift-cards")
}

/// The only columns the promotion form renders and writes.
const PROMO_FIELDS: &[&str] = &["code", "label", "amount_cents", "visible"];

/// Server-rendered promotion pages. They apply the global scope like
/// the API, need its Bearer token and codenames, and every POST
/// needs the CSRF token.
fn promotion_pages(auth: &JwtAuth) -> Router<AppState> {
    let tera = views::promotion_templates();
    let s = Promotion::SCHEMA;
    Router::new()
        .merge(
            ListView::for_model(s)
                .permissions_for_model()
                .order_by("id", true)
                .tenant_router("/promos", tera.clone()),
        )
        .merge(
            CreateView::for_model(s, PROMO_FIELDS)
                .permissions_for_model()
                .success_url("/promos")
                .tenant_router("/promos", tera.clone()),
        )
        .merge(
            DetailView::for_model(s)
                .permissions_for_model()
                .tenant_router("/promos", tera.clone()),
        )
        .merge(
            UpdateView::for_model(s, PROMO_FIELDS)
                .permissions_for_model()
                .success_url("/promos")
                .tenant_router("/promos", tera.clone()),
        )
        .merge(
            DeleteView::for_model(s)
                .permissions_for_model()
                .success_url("/promos")
                .tenant_router("/promos", tera),
        )
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            require_bearer,
        ))
        .with_state(())
}

/// `GET /api/v1/account` for scripts, over HTTP Basic against the
/// tenant's users; the login rate limits apply to it too (#1609).
fn account() -> Router<AppState> {
    use rustango::tenancy::auth_backends::{BoxedBackend, ModelBackend};
    use rustango::tenancy::middleware::{CurrentUser, RouterAuthExt as _};
    let backends: Vec<BoxedBackend> = vec![Arc::new(ModelBackend)];
    Router::new()
        .route(
            "/api/v1/account",
            get(|CurrentUser(u): CurrentUser| async move {
                Json(serde_json::json!({ "user": u.map(|u| u.username().to_owned()) }))
            }),
        )
        .require_auth(backends)
}

/// A retried payment POST must not charge twice, and must not replay
/// another caller's or another tenant's answer. A Bearer token and the
/// order change codename, as `confirm`.
#[must_use]
pub fn payments(auth: &JwtAuth, cache: rustango::cache::BoxedCache) -> Router<AppState> {
    Router::new()
        .route("/api/v1/payments", post(payment))
        .route("/api/v1/refunds", post(payment))
        .idempotency(IdempotencyLayer::new(cache).scope(format!("{}.payments", cache_namespace())))
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            require_bearer,
        ))
}

async fn payment(
    t: Tenant<crate::Db>,
    Extension(user): Extension<AuthenticatedUser>,
    body: Json<serde_json::Value>,
) -> Result<Response, Response> {
    may_change_orders(&t, &user).await?;
    Ok(probes::payment(body).await.into_response())
}

/// 403 unless `user` holds the order change codename on this tenant, and 503
/// when a retry can help.
async fn may_change_orders(
    t: &Tenant<crate::Db>,
    user: &AuthenticatedUser,
) -> Result<(), Response> {
    let codename = rustango::auth::permissions::codename_for::<Order>("change");
    let refused = match has_perm(user.id(), &codename, t.pool()).await {
        Ok(true) => return Ok(()),
        Ok(false) => ApiError::forbidden(format!("needs `{codename}`")),
        // The framework maps a database error: 503 when it is away.
        Err(TenancyError::Exec(e)) => return Err(fail(e)),
        Err(e) => ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "commerce::urls", e),
    };
    Err(refused.into_response())
}

/// The status a framework error stands for: `server_error` is always a 500.
fn fail(e: impl Into<RustangoError>) -> Response {
    e.into().into_response()
}

/// The same for a tenant's pool, as the `Tenant` extractor answers it.
fn tenant_fail(e: TenancyError) -> Response {
    TenantRejection::from(e).into_response()
}

fn probe_routes() -> Router<AppState> {
    Router::new()
        .route("/_soak/ip", get(probes::client_ip))
        // Refuses every IPv4 client. On a dual-stack listener those
        // arrive as `::ffff:a.b.c.d` and must still match (#1673).
        .merge(
            Router::new()
                .route("/_soak/v4-blocked", get(|| async { "reached" }))
                .ip_filter(IpFilterLayer::block(["0.0.0.0/0"]).expect("valid CIDR")),
        )
        .route("/_soak/service-token", get(probes::service_token))
        .route("/_soak/whoami", get(whoami))
        .route(
            "/_soak/webhooks/probe",
            post(|Json(b): Json<serde_json::Value>| probes::webhook_probe(b)),
        )
        .route(
            "/_soak/hook-sink/{nonce}",
            get(|Path(n): Path<String>| probes::hook_sink_count(n))
                .post(|Path(n): Path<String>| probes::hook_sink_hit(n)),
        )
        .route(
            "/_soak/scopes/seed",
            post(|t: Tenant<crate::Db>| async move { probes::scopes_seed(t.pool()).await }),
        )
        .route("/_soak/scopes/row/{pk}", get(scopes_row))
        .route(
            "/_soak/scopes/shortcuts",
            post(|t: Tenant<crate::Db>| async move { probes::scopes_shortcuts(t.pool()).await }),
        )
        .route(
            "/_soak/audit/probe",
            post(|t: Tenant<crate::Db>| async move { probes::audit_probe(t.pool()).await }),
        )
        .route(
            "/_soak/dml/bounded",
            post(|t: Tenant<crate::Db>| async move { probes::dml_bounded(t.pool()).await }),
        )
        .route(
            "/_soak/dml/atomic",
            post(|t: Tenant<crate::Db>| async move { probes::dml_atomic(t.pool()).await }),
        )
        .route("/_soak/dbcache", post(dbcache))
        .route("/_soak/sso/seed", post(sso_seed))
}

async fn scopes_row(t: Tenant<crate::Db>, Path(pk): Path<i64>) -> ProbeResult {
    probes::scopes_row(t.pool(), pk).await
}

/// The registry is MySQL on `saas-my`, which is where long keys used
/// to truncate (#1674).
async fn dbcache(State(st): State<AppState>, Json(b): Json<serde_json::Value>) -> ProbeResult {
    probes::dbcache(&st.registry, b).await
}

/// Who the tenant session cookie belongs to, via `SessionUser`, which
/// must resolve on every backend.
async fn whoami(t: Tenant<crate::Db>, user: SessionUser) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "tenant": t.org.slug,
        "user": user.0.map(|u| u.username),
    }))
}

/// Whether `sso-user` may enter the admin.
#[derive(serde::Deserialize)]
struct SsoSeed {
    #[serde(default)]
    access: bool,
}

/// SSO providers against the soak's fake IdP, and emails on the three
/// SSO users `bootstrap.sh` created. Idempotent.
async fn sso_seed(t: Tenant<crate::Db>, Query(q): Query<SsoSeed>) -> ProbeResult {
    use rustango::auth::permissions::{
        clear_user_perm, set_user_perm, Grantor, UserId, ACCESS_ADMIN_CODENAME,
    };
    use rustango::auth::sso::SsoProvider;
    use rustango::auth::User;
    use rustango::sql::FetcherPool as _;
    probes::gate()?;
    let pool = t.pool();
    let err = |e: &dyn std::fmt::Display| rustango::server_error(e);
    let issuer = std::env::var("SOAK_IDP_ISSUER").unwrap_or_else(|_| "http://idp:9000".into());
    // `idp-strict` never links by email; `idp-link` opts in.
    for (slug, allow_email_link) in [("idp-strict", false), ("idp-link", true)] {
        let have: Vec<SsoProvider> = SsoProvider::objects()
            .filter("slug", slug)
            .fetch(pool)
            .await
            .map_err(|e| err(&e))?;
        if !have.is_empty() {
            continue;
        }
        let mut row = {
            let mut p = SsoProvider::new(slug, "oidc", "soak-client", "soak-client-secret");
            p.label = format!("Sign in with {slug}");
            p.issuer_url = Some(issuer.clone());
            p.allow_email_link = allow_email_link;
            p
        };
        row.insert(pool).await.map_err(|e| err(&e))?;
    }
    let mut users = serde_json::Map::new();
    for name in ["sso-user", "sso-staff", "sso-super", "sso-other"] {
        let found: Vec<User> = User::objects()
            .filter("username", name)
            .fetch(pool)
            .await
            .map_err(|e| err(&e))?;
        let Some(mut u) = found.into_iter().next() else {
            continue;
        };
        u.email = Some(format!("{name}@{}.example.test", t.org.slug));
        u.save(pool).await.map_err(|e| err(&e))?;
        let id = u.id.get().copied().unwrap_or_default();
        let uid = UserId::new(id);
        // Email never links an account with rights, so `sso-user` starts with
        // none and gets access after the link.
        if name == "sso-user" && !q.access {
            clear_user_perm(Grantor::System, uid, ACCESS_ADMIN_CODENAME, pool)
                .await
                .map_err(|e| err(&e))?;
        }
        // Staff may also work on the link table.
        let codes: &[&str] = match name {
            "sso-user" if q.access => &[ACCESS_ADMIN_CODENAME],
            "sso-staff" => &[
                ACCESS_ADMIN_CODENAME,
                "rustango_sso_links.add",
                "rustango_sso_links.change",
                "rustango_sso_links.view",
            ],
            _ => &[],
        };
        for code in codes {
            set_user_perm(Grantor::System, uid, code, true, pool)
                .await
                .map_err(|e| err(&e))?;
        }
        users.insert(
            name.into(),
            serde_json::json!({ "id": id, "email": u.email }),
        );
    }
    Ok(Json(
        serde_json::json!({ "issuer": issuer, "users": users }),
    ))
}

/// The proxies whose `X-Forwarded-For` this deployment believes, from
/// `TRUSTED_PROXIES` (comma-separated CIDRs). Unset trusts none.
fn real_ip_layer() -> rustango::middleware::real_ip::RealIpLayer {
    let nets: Vec<String> = std::env::var("TRUSTED_PROXIES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let layer = rustango::middleware::real_ip::RealIpLayer::default();
    if nets.is_empty() {
        return layer;
    }
    layer
        .trust_proxies(nets)
        .expect("TRUSTED_PROXIES holds valid CIDRs")
}

/// The one cached route, and the one place tenancy makes page caching
/// dangerous.
///
/// `CachePageLayer` keys on `(method, path, vary-on header values)`.
/// Every tenant's storefront is the *same path* — `/shop/products` —
/// so without `vary_on(["host"])` the first tenant to warm the cache
/// serves its catalogue to every other tenant. That is a cross-tenant
/// leak produced by a caching layer doing exactly what it says.
///
/// `cache_authenticated` is deliberately left off: a request carrying
/// `Cookie` or `Authorization` then bypasses the cache entirely, which
/// is right for a storefront that renders a signed-in user's name.
fn storefront(cache: rustango::cache::BoxedCache) -> Router<AppState> {
    Router::new()
        .route("/shop/products", get(views::storefront))
        .layer(
            rustango::cache::page::CachePageLayer::new(cache)
                .timeout(std::time::Duration::from_secs(30))
                .key_prefix(&cache_namespace())
                .vary_on(["host"]),
        )
}

/// The page cache's key prefix, namespaced per deployment.
///
/// `vary_on(["host"])` separates tenants. It does **not** separate
/// *deployments*, and a shared Redis needs both: the soak fleet runs six
/// app instances — two apps across three dialects, each with its own
/// database — against one Redis, and `/shop/products` is the same path
/// on every one of them. With a bare literal prefix they all shared a
/// key per Host, and a single-tenant instance's catalogue was served to
/// the multi-tenant one under the same tenant hostname. Found by running
/// the fleet and reading the page.
///
/// That is not a soak artifact. Any two deployments pointed at one cache
/// — blue/green, a staging tier sharing prod's Redis, two services
/// behind one hostname — collide the same way, and the symptom is the
/// wrong page rather than an error.
///
/// The crate name separates the two apps; `RUSTANGO_CACHE_NAMESPACE`
/// separates instances of the same app.
fn cache_namespace() -> String {
    let instance = std::env::var("RUSTANGO_CACHE_NAMESPACE").unwrap_or_else(|_| "default".into());
    format!("{}.{instance}.storefront", env!("CARGO_PKG_NAME"))
}

fn products() -> Router {
    ViewSet::for_model(
        Product::SCHEMA,
        &[
            "id",
            "sku",
            "name",
            "description",
            "price_cents",
            "active",
            "created_at",
        ],
    )
    .permissions_for_model::<Product>()
    .serializer::<ProductSerializer>()
    .filter_fields(&["active", "sku"])
    .search_fields(&["sku", "name"])
    .ordering_fields(&["created_at", "price_cents", "sku"])
    .limit_offset_pagination()
    .page_size(25)
    .max_page_size(200)
    .tenant_router("/api/v1/products")
}

/// What the two order APIs render and write.
const ORDER_FIELDS: &[&str] = &[
    "id",
    "reference",
    "customer_id",
    "assigned_picker_id",
    "note",
    "status",
    "total_cents",
    "placed_at",
];

/// Cursor pagination — deliberately the *other* style, so both
/// paginators are exercised by the same soak.
fn orders() -> Router {
    ViewSet::for_model(Order::SCHEMA, ORDER_FIELDS)
        .permissions_for_model::<Order>()
        .serializer::<OrderSerializer>()
        .filter_fields(&["status", "customer_id"])
        .cursor_pagination_desc("placed_at")
        .page_size(25)
        .tenant_router("/api/v1/orders")
}

/// The same model with **no serializer** — the control for `/orders`.
///
/// This route existed because it had to: until #1454 a serializer could
/// not declare a foreign-key field at all, so a serializer-less ViewSet
/// was the only way to reach the nullable-`bigint` binder (#1450) from
/// HTTP. It is kept now that `OrderSerializer` carries the FK, because
/// the two together are what distinguish "the binder works" from "the
/// serializer happens to hide the column".
fn orders_raw() -> Router {
    ViewSet::for_model(Order::SCHEMA, ORDER_FIELDS)
        .permissions_for_model::<Order>()
        .filter_fields(&["status", "customer_id"])
        .limit_offset_pagination()
        .tenant_router("/api/v1/orders-raw")
}

/// The bulk-create endpoint (#1403).
fn order_lines() -> Router {
    ViewSet::for_model(
        OrderLine::SCHEMA,
        &[
            "id",
            "order_id",
            "product_id",
            "quantity",
            "unit_price_cents",
        ],
    )
    .permissions_for_model::<OrderLine>()
    .filter_fields(&["order_id", "product_id"])
    .page_size(50)
    .tenant_router("/api/v1/order-lines")
}

fn customers() -> Router {
    ViewSet::for_model(
        Customer::SCHEMA,
        &["id", "email", "full_name", "loyalty_tier", "created_at"],
    )
    .permissions_for_model::<Customer>()
    .serializer::<CustomerSerializer>()
    .filter_fields(&["loyalty_tier"])
    .search_fields(&["email", "full_name"])
    .limit_offset_pagination()
    .tenant_router("/api/v1/customers")
}

fn inventory() -> Router {
    ViewSet::for_model(
        InventoryItem::SCHEMA,
        &["id", "product_id", "location", "on_hand", "updated_at"],
    )
    .permissions_for_model::<InventoryItem>()
    .filter_fields(&["product_id", "location"])
    .limit_offset_pagination()
    .tenant_router("/api/v1/inventory")
}

/// Dispatch onto **this tenant's** queue.
///
/// `jobs.on(&t)` binds the queue to the tenant the resolver found, so the
/// jobs land in that tenant's own `rustango_jobs` and run on its pool.
async fn confirm_order(
    State(st): State<AppState>,
    Extension(jobs): Extension<TenantJobs>,
    t: Tenant<crate::Db>,
    Extension(user): Extension<AuthenticatedUser>,
    Path(id): Path<i64>,
) -> Result<Response, Response> {
    may_change_orders(&t, &user).await?;
    let slug = t.org.slug.clone();
    let queue = jobs.on(&t);

    queue
        .dispatch(&OrderConfirmation {
            tenant: slug.clone(),
            order_id: id,
        })
        .await
        .map_err(fail)?;
    queue
        .dispatch(&FlakyPaymentCapture {
            tenant: slug.clone(),
            order_id: id,
            fail_ratio_pct: st.fail_ratio_pct,
        })
        .await
        .map_err(fail)?;
    if id % 50 == 0 {
        queue
            .dispatch(&jobs::FatalProbe {
                tenant: slug.clone(),
                order_id: id,
            })
            .await
            .map_err(fail)?;
    }
    tracing::info!(order = id, tenant = %slug, "order queued for fulfilment");
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "order_id": id, "tenant": slug, "queued": true })),
    )
        .into_response())
}

async fn verify_orders(
    State(st): State<AppState>,
    t: Tenant<crate::Db>,
    Json(b): Json<ledger::Confirmed>,
) -> Result<Json<serde_json::Value>, RustangoError> {
    ledger::verify(t.pool(), &t.org.slug, st.fail_ratio_pct, b).await
}

/// Queue slow jobs and answer their ids, so a killed worker holds some.
/// `{"queue": "bulk"}` sends them to the slow queue.
async fn slow_jobs(
    Extension(jobs): Extension<TenantJobs>,
    t: Tenant<crate::Db>,
    Json(b): Json<ledger::Slow>,
) -> Result<Response, RustangoError> {
    if let Err(refused) = probes::gate() {
        return Ok(refused.into_response());
    }
    let mut queue = jobs.on(&t);
    if let Some(name) = b.queue {
        queue = queue.queue(QueueName::new(name)?);
    }
    let mut ids = Vec::new();
    for _ in 0..b.count {
        let job = SlowProbe {
            tenant: t.org.slug.clone(),
            millis: b.millis,
        };
        let queued = queue.enqueue(&job, Dispatch::now()).await?;
        ids.push(queued.id().as_str().to_owned());
    }
    Ok(Json(serde_json::json!({ "ids": ids })).into_response())
}

/// Which tenant did this request actually reach?
///
/// The harness asserts on `tenant` here rather than trusting the `Host`
/// header it sent: the resolver caches negative results for 30s, so
/// "the tenant I meant" and "the tenant I got" can differ for a minute
/// after provisioning.
async fn soak_info(State(st): State<AppState>, t: Tenant<crate::Db>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "app": "platform_commerce_saas",
        "tenancy": "multi",
        "tenant": t.org.slug,
        "dialect": t.pool().dialect().name(),
        "version": env!("CARGO_PKG_VERSION"),
        // #1456. A default here means the sizing never reached the
        // pools, which is a connection-exhaustion outage waiting for
        // the twentieth tenant rather than a cosmetic mismatch.
        "pool": {
            "max_connections": st.pool_cfg.database_pool_max_connections,
            "min_connections": st.pool_cfg.database_pool_min_connections,
            "cache_max": st.pool_cfg.max_cached_database_pools,
            "scoped_cache_max": st.pool_cfg.max_cached_scoped_pools,
        },
    }))
}

async fn soak_jobs(t: Tenant<crate::Db>) -> Result<Json<serde_json::Value>, RustangoError> {
    Ok(Json(serde_json::json!({
        "tenant": t.org.slug,
        "pending": ledger::waiting(t.pool()).await?,
        "registered": jobs::registered_job_names(),
    })))
}

/// The tenant `slug` from the registry, active or not, and its pool.
async fn registry_tenant(
    st: &AppState,
    ctx: &TenantContext<crate::Db>,
    slug: &str,
) -> Result<(Org, rustango::sql::Pool), Response> {
    let org = Org::objects()
        .filter("slug", slug.to_owned())
        .first(&st.registry)
        .await
        .map_err(fail)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("no tenant `{slug}`")).into_response())?;
    let pool = ctx.pools.scoped_pool(&org).await.map_err(tenant_fail)?;
    Ok((org, pool))
}

/// Jobs waiting for a tenant that may be deactivated, so the driver can
/// tell workers that stopped from workers that are slow.
async fn soak_tenant_pending(
    State(st): State<AppState>,
    Extension(ctx): Extension<Arc<TenantContext<crate::Db>>>,
    Path(slug): Path<String>,
) -> Result<Json<serde_json::Value>, Response> {
    let (_, pool) = registry_tenant(&st, &ctx, &slug).await?;
    let pending = ledger::waiting(&pool).await.map_err(fail)?;
    Ok(Json(
        serde_json::json!({ "tenant": slug, "pending": pending }),
    ))
}

/// Queue one job for a tenant by its `Org`, as a scheduled task would.
/// Works while the tenant is deactivated: the row waits. `FatalProbe`
/// needs no order row and ends in one attempt.
async fn soak_tenant_dispatch(
    State(st): State<AppState>,
    Extension(ctx): Extension<Arc<TenantContext<crate::Db>>>,
    Extension(jobs): Extension<TenantJobs>,
    Path(slug): Path<String>,
) -> Result<StatusCode, Response> {
    if std::env::var("SOAK_ALLOW_TENANT_MUTATION").as_deref() != Ok("1") {
        return Err((
            StatusCode::FORBIDDEN,
            "set SOAK_ALLOW_TENANT_MUTATION=1 to enable this endpoint",
        )
            .into_response());
    }
    let (org, _) = registry_tenant(&st, &ctx, &slug).await?;
    jobs.for_org(&org, &ctx.pools)
        .await
        .map_err(tenant_fail)?
        .dispatch(&jobs::FatalProbe {
            tenant: slug,
            order_id: 0,
        })
        .await
        .map_err(fail)?;
    Ok(StatusCode::ACCEPTED)
}

/// Flip a tenant's `active` flag, so the soak can watch a deactivated
/// tenant's workers stop.
///
/// Gated on `SOAK_ALLOW_TENANT_MUTATION`, off by default. An endpoint
/// that deactivates tenants is not something an example should mount
/// just because it is convenient for a harness.
async fn soak_set_tenant_active(
    State(st): State<AppState>,
    Path(slug): Path<String>,
    body: String,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if std::env::var("SOAK_ALLOW_TENANT_MUTATION").as_deref() != Ok("1") {
        return Err((
            StatusCode::FORBIDDEN,
            "set SOAK_ALLOW_TENANT_MUTATION=1 to enable this endpoint".to_owned(),
        ));
    }
    let active = body.trim() != "false";

    // The registry, not the calling tenant's own database: `Org` lives
    // there.
    let updated = Org::objects()
        .filter("slug", slug.clone())
        .update()
        .set("active", active)
        .execute(&st.registry)
        .await
        .map_err(rustango::server_error)?;

    if updated == 0 {
        return Err((StatusCode::NOT_FOUND, format!("no tenant `{slug}`")));
    }
    tracing::info!(tenant = %slug, active, "tenant active flag changed by _soak endpoint");
    Ok(Json(
        serde_json::json!({ "tenant": slug, "active": active, "updated": updated }),
    ))
}
