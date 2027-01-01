//! `#[serializer(computed_batch = "fn")]`: one call fills a field for every
//! rendered row, on every backend and in both tenant modes.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "serializer"))]

use axum::Extension;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request};
use rustango::api::serializer::SerializerContext;
use rustango::api::viewset::ViewSet;
use rustango::auth::{AuthenticatedUser, UserId};
use rustango::core::Model as _;
use rustango::sql::{Auto, CounterPool as _, ExecError, FetcherPool as _, ForeignKey, Pool};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{tri_dialect_test, Model, Serializer};
use serde_json::{json, Value};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vcb_shop", app = "vs_computed_batch_tri")]
pub struct Shop {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vcb_order", app = "vs_computed_batch_tri")]
pub struct Order {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub shop: ForeignKey<Shop>,
}

/// Its table is never created, so every query on it fails.
#[derive(Model, Debug, Clone)]
#[rustango(table = "vcb_ghost", app = "vs_computed_batch_tri", managed = false)]
pub struct Ghost {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

static CALLS: AtomicUsize = AtomicUsize::new(0);
static SECRET_CALLS: AtomicUsize = AtomicUsize::new(0);
static BROKEN: AtomicBool = AtomicBool::new(false);

#[derive(Serializer, Debug, Clone, Default)]
#[serializer(model = Shop)]
pub struct ShopSer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    pub name: String,
    #[serializer(computed_batch = "order_counts")]
    pub orders: i64,
    #[serializer(computed_batch = "secrets", requires_perm = "vcb_shop.audit")]
    pub secret: Option<String>,
}

impl ShopSer {
    async fn order_counts(
        _: &SerializerContext,
        pool: &Pool,
        shops: &[Shop],
    ) -> Result<HashMap<i64, i64>, ExecError> {
        CALLS.fetch_add(1, Ordering::SeqCst);
        if BROKEN.load(Ordering::SeqCst) {
            return Ghost::objects().fetch(pool).await.map(|_| HashMap::new());
        }
        let ids: Vec<i64> = shops.iter().filter_map(|s| s.id.get().copied()).collect();
        let mut out = HashMap::new();
        for o in Order::objects().fetch(pool).await? {
            let shop = *o.shop.key();
            if ids.contains(&shop) {
                *out.entry(shop).or_insert(0) += 1;
            }
        }
        Ok(out)
    }

    async fn secrets(
        _: &SerializerContext,
        _: &Pool,
        shops: &[Shop],
    ) -> Result<HashMap<i64, Option<String>>, ExecError> {
        SECRET_CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(shops
            .iter()
            .filter_map(|s| s.id.get().map(|id| (*id, Some(format!("s{id}")))))
            .collect())
    }
}

/// Renders its shop through [`ShopSer`], nested.
#[derive(Serializer, Debug, Clone, Default)]
#[serializer(model = Order)]
pub struct OrderSer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    #[serializer(nested)]
    pub shop: ShopSer,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    BROKEN.store(false, Ordering::SeqCst);
    drop_table(pool, Order::SCHEMA.table).await;
    fresh_table::<Shop>(pool).await;
    fresh_table::<Order>(pool).await;
    seed(pool).await;
}

/// Shops 1–3 with 2, 1 and 0 orders.
async fn seed(pool: &Pool) {
    for name in ["a", "b", "c"] {
        Shop {
            id: Auto::Unset,
            name: name.into(),
        }
        .insert(pool)
        .await
        .expect("shop");
    }
    for shop in [1, 1, 2] {
        Order {
            id: Auto::Unset,
            shop: ForeignKey::new(shop),
        }
        .insert(pool)
        .await
        .expect("order");
    }
}

async fn send(app: &axum::Router, line: &str, org: Option<&str>, body: Value) -> (u16, Value) {
    let (method, uri) = line.split_once(' ').unwrap();
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(org) = org {
        req = req.header("x-org", org);
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn shops() -> ViewSet {
    ViewSet::for_model(Shop::SCHEMA, &["id", "name"])
        .allow_anonymous()
        .ordering(&[("id", false)])
        .serializer::<ShopSer>()
}

fn orders_of(v: &Value) -> Vec<i64> {
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["orders"].as_i64().unwrap())
        .collect()
}

/// One call for the whole page, each row with its own value; a hidden field
/// is neither shown nor computed.
async fn one_call_fills_every_row(pool: &Pool) {
    let app = shops().router("/shops", pool.clone());
    let (calls, secrets) = (
        CALLS.load(Ordering::SeqCst),
        SECRET_CALLS.load(Ordering::SeqCst),
    );
    let (status, v) = send(&app, "GET /shops", None, Value::Null).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(orders_of(&v), [2, 1, 0], "{v}");
    assert!(v["results"][0].get("secret").is_none(), "{v}");
    assert_eq!(CALLS.load(Ordering::SeqCst), calls + 1);
    assert_eq!(SECRET_CALLS.load(Ordering::SeqCst), secrets, "skipped");

    let root = AuthenticatedUser::new(UserId::new(1), "root").superuser(true);
    let app = app.layer(Extension(root));
    let (_, v) = send(&app, "GET /shops/2", None, Value::Null).await;
    assert_eq!(
        (&v["orders"], &v["secret"]),
        (&json!(1), &json!("s2")),
        "{v}"
    );
    assert_eq!(SECRET_CALLS.load(Ordering::SeqCst), secrets + 1);
}

/// A nested serializer's field keeps its default.
async fn not_inside_a_nested_serializer(pool: &Pool) {
    let app = ViewSet::for_model(Order::SCHEMA, &["id", "shop"])
        .allow_anonymous()
        .serializer::<OrderSer>()
        .select_related(&["shop"])
        .router("/orders", pool.clone());
    let calls = CALLS.load(Ordering::SeqCst);
    let (status, v) = send(&app, "GET /orders/1", None, Value::Null).await;
    assert_eq!((status, &v["shop"]["name"]), (200, &json!("a")), "{v}");
    assert_eq!(v["shop"]["orders"], 0);
    assert_eq!(CALLS.load(Ordering::SeqCst), calls);
}

/// A saved write whose answer cannot be computed gives the key, so a client
/// does not write it twice; a read is a 500.
async fn a_failure_after_a_write_answers_the_key(pool: &Pool) {
    let app = shops().router("/shops", pool.clone());
    BROKEN.store(true, Ordering::SeqCst);
    let (status, v) = send(&app, "POST /shops", None, json!({"name": "new"})).await;
    let read = send(&app, "GET /shops", None, Value::Null).await.0;
    let (patched, p) = send(&app, "PATCH /shops/1", None, json!({"name": "A"})).await;
    let (bulk, b) = send(
        &app,
        "POST /shops",
        None,
        json!([{"name": "x"}, {"name": "y"}]),
    )
    .await;
    BROKEN.store(false, Ordering::SeqCst);
    let id = v["id"].as_i64().expect("key");
    assert_eq!((status, &v), (201, &json!({ "id": id })), "{v}");
    assert_eq!(read, 500);
    assert_eq!((patched, &p), (200, &json!({"id": 1})), "{p}");
    assert_eq!((bulk, b.as_array().map(Vec::len)), (201, Some(2)), "{b}");
    assert_eq!(Shop::objects().count(pool).await.unwrap(), 6);
}

/// The function gets the pool once the page's own reads returned their
/// connection: a pool of one still answers.
async fn a_pool_of_one_answers(pool: &Pool) {
    let one: Pool = match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => {
            let url = rustango::testkit::matrix::Backend::Postgres.url().unwrap();
            let p = rustango::sql::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(std::time::Duration::from_secs(5));
            Pool::Postgres(p.connect(&url).await.unwrap())
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => {
            let url = rustango::testkit::matrix::Backend::MySql.url().unwrap();
            let p = rustango::sql::MySqlPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(std::time::Duration::from_secs(5));
            Pool::Mysql(p.connect(&url).await.unwrap())
        }
        // An in-memory database lives in its own pool: use the given one.
        #[allow(unreachable_patterns)]
        _ => pool.clone(),
    };
    let app = shops().router("/shops", one);
    let (status, v) = send(&app, "GET /shops", None, Value::Null).await;
    assert_eq!((status, orders_of(&v)), (200, vec![2, 1, 0]));
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        one_call_fills_every_row,
        not_inside_a_nested_serializer,
        a_failure_after_a_write_answers_the_key,
        a_pool_of_one_answers,
    ],
}

/// The function reads the routed tenant's database.
async fn the_function_gets_the_tenants_pool<DB: rustango::tenancy::TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
    tt.create_tables(&[Shop::SCHEMA, Order::SCHEMA])
        .await
        .expect("tables");
    seed(&tt.pool(Side::A).await.expect("pool")).await;
    let b = tt.pool(Side::B).await.expect("pool");
    Shop {
        id: Auto::Unset,
        name: "b's".into(),
    }
    .insert(&b)
    .await
    .expect("shop");
    let ctx = Arc::new(rustango::tenancy::extractors::TenantContext::new(
        Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(vec![3; 32]),
        SessionSecret::from_bytes(vec![4; 32]),
    ));
    let app = shops().tenant_router("/shops").layer(Extension(ctx));
    let (status, v) = send(&app, "GET /shops", Some(tt.slug(Side::A)), Value::Null).await;
    assert_eq!((status, orders_of(&v)), (200, vec![2, 1, 0]), "{v}");
    let (status, v) = send(&app, "GET /shops", Some(tt.slug(Side::B)), Value::Null).await;
    assert_eq!((status, orders_of(&v)), (200, vec![0]), "{v}");
}

rustango::two_tenants_test! {
    scenarios: [the_function_gets_the_tenants_pool],
}
