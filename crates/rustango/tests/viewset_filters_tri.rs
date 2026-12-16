//! `ViewSet` `filter_fields` query params on every backend, and the
//! nullable-cursor refusal.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    any(feature = "admin", feature = "tenancy")
))]

use axum::body::Body;
use std::collections::HashMap;

use axum::http::{Request, StatusCode};
use rustango::core::Model as _;
use rustango::core::{Filter, JsonAs, ModelSchema, Op, SqlValue, WhereExpr};
use rustango::sql::{Auto, Pool};
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vs_filters_item")]
#[rustango(app = "viewset_filters_tri")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    pub category_id: Option<i64>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub price: i64,
    pub meta: serde_json::Value,
}

async fn seed(pool: &Pool, name: &str, category_id: Option<i64>, at: &str, price: i64) {
    let meta = match name {
        "alpha" => serde_json::json!({"status": "open", "n": 3}),
        "beta" => serde_json::json!({"status": "closed", "n": 10}),
        _ => serde_json::json!({"n": "x"}),
    };
    Item {
        id: Auto::default(),
        name: name.into(),
        category_id,
        created_at: at.parse().expect("instant"),
        price,
        meta,
    }
    .insert(pool)
    .await
    .expect("seed");
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Item>(pool).await;
    seed(pool, "alpha", Some(1), "2024-01-01T00:00:00Z", 10).await;
    seed(pool, "beta", Some(2), "2024-01-31T23:30:00Z", 20).await;
    seed(pool, "gamma", None, "2024-02-01T00:00:00Z", 30).await;
}

/// A custom backend owning `price__min` on a field in `filter_fields`.
fn price_min(params: &HashMap<String, String>, _: &'static ModelSchema) -> Vec<WhereExpr> {
    params
        .get("price__min")
        .and_then(|v| v.parse::<i64>().ok())
        .map(|min| WhereExpr::Predicate(Filter::new("price", Op::Gte, SqlValue::I64(min))))
        .into_iter()
        .collect()
}

fn app(pool: &Pool) -> axum::Router {
    use rustango::api::viewset::ViewSet;
    ViewSet::for_model(
        Item::SCHEMA,
        &["id", "name", "category_id", "created_at", "price"],
    )
    .allow_anonymous()
    .filter_fields(&["category_id", "name", "created_at"])
    .search_fields(&["name"])
    .router("/items", pool.clone())
    .merge(
        ViewSet::for_model(
            Item::SCHEMA,
            &["id", "name", "category_id", "created_at", "price"],
        )
        .allow_anonymous()
        .filter_fields(&["price", "created_at"])
        .filter_backend(price_min)
        .filter_backend_params(&["price__min"])
        .router("/priced", pool.clone()),
    )
    .merge(
        ViewSet::for_model(Item::SCHEMA, &["id", "name"])
            .allow_anonymous()
            .filter_fields(&["meta"])
            .filter_json_paths(&[
                ("meta__status", JsonAs::String),
                ("meta__n", JsonAs::Number),
            ])
            .router("/meta", pool.clone()),
    )
    .merge(
        ViewSet::for_model(Item::SCHEMA, &["id", "name"])
            .allow_anonymous()
            .filter_json_paths(&[("meta__n", JsonAs::Number)])
            .router("/paths", pool.clone()),
    )
}

/// Status and the result names, in id order.
async fn get(pool: &Pool, uri: &str) -> (StatusCode, Vec<String>, String) {
    let resp = app(pool)
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    let names = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v["results"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|r| r["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    (status, names, body)
}

/// #2226: `?category_id=` used to compare to NULL and return no rows.
async fn an_empty_value_is_no_filter(pool: &Pool) {
    let (status, names, body) = get(pool, "/items?category_id=").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(names, ["alpha", "beta", "gamma"], "{body}");
}

/// #2227: a bad value or an unknown lookup used to drop the filter.
async fn a_bad_filter_is_400_naming_the_param(pool: &Pool) {
    for uri in [
        "/items?category_id=abc",
        "/items?category_id__in=1,abc",
        "/items?category_id__frobulate=1",
        "/items?name__regex=a",
        "/items?created_at__gt=2024-01-31",
        "/items?name__year=2024",
    ] {
        let (status, _, body) = get(pool, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        let param = uri.split(['?', '=']).nth(1).unwrap();
        assert!(body.contains(param), "{uri}: {body}");
    }
}

/// #2227: ORM lookups the ViewSet did not know.
async fn orm_lookups_filter(pool: &Pool) {
    for (uri, want) in [
        ("/items?name__iexact=ALPHA", &["alpha"][..]),
        ("/items?category_id__range=2,5", &["beta"]),
        ("/items?created_at__date=2024-01-31", &["beta"]),
        ("/items?created_at__month=1", &["alpha", "beta"]),
        (
            "/items?created_at__year__gte=2024",
            &["alpha", "beta", "gamma"],
        ),
        (
            "/items?created_at__date__gte=2024-01-31",
            &["beta", "gamma"],
        ),
        // A plain date is the whole UTC day on a datetime.
        ("/items?created_at__gte=2024-01-31", &["beta", "gamma"]),
        ("/items?created_at__lte=2024-01-31", &["alpha", "beta"]),
    ] {
        let (status, names, body) = get(pool, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(names, want, "{uri}: {body}");
    }
}

/// #2264: with a filter backend, an unknown lookup is the backend's key.
async fn a_backend_owns_unknown_lookups(pool: &Pool) {
    let (status, names, body) = get(pool, "/priced?price__min=20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(names, ["beta", "gamma"], "{body}");
    // A lookup the ViewSet knows still refuses a bad value.
    let (status, _, body) = get(pool, "/priced?price__gte=abc").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// With a backend mounted, a typo'd lookup is still a 400, not a dropped filter.
async fn a_typo_lookup_is_400_with_a_backend(pool: &Pool) {
    for uri in [
        "/priced?price__gtee=20",
        "/priced?price__mni=20",
        "/priced?created_at__year__gtt=2024",
    ] {
        let (status, _, body) = get(pool, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert!(body.contains("unknown lookup"), "{uri}: {body}");
    }
}

/// #2264: LIKE on a non-string column was a DB error on PostgreSQL.
async fn a_like_lookup_on_a_number_is_400(pool: &Pool) {
    for uri in [
        "/items?category_id__iexact=1",
        "/items?category_id__contains=1",
    ] {
        let (status, _, body) = get(pool, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    }
}

/// Postgres refuses a NUL byte in text, so every backend answers 400, not 500.
async fn a_nul_byte_in_a_filter_or_search_is_400(pool: &Pool) {
    for uri in [
        "/items?name=a%00b",
        "/items?name__icontains=a%00b",
        "/items?name__in=x,a%00b",
        "/items?search=a%00b",
    ] {
        let (status, _, body) = get(pool, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    }
}

/// `filter_json_paths` opens only the declared full paths, typed.
async fn json_paths_filter_only_when_declared(pool: &Pool) {
    for (uri, want) in [
        ("/meta?meta__status=open", &["alpha"][..]),
        ("/meta?meta__status__icontains=LOS", &["beta"]),
        ("/meta?meta__n__gt=5", &["beta"]),
        ("/meta?meta__n__in=3,10", &["alpha", "beta"]),
        ("/meta?meta__n__lte=3.5", &["alpha"]),
        ("/meta?meta__status__isnull=true", &["gamma"]),
        // Not declared and `meta` is not a filter field here: ignored.
        ("/paths?meta__status=open", &["alpha", "beta", "gamma"]),
    ] {
        let (status, names, body) = get(pool, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(names, want, "{uri}: {body}");
    }
    for uri in [
        "/meta?meta__n=abc",
        "/meta?meta__n__gt=abc",
        "/meta?meta__n__contains=1",
        // `filter_fields(["meta"])` opens no key path.
        "/meta?meta__other=1",
        "/meta?meta__status__sub=1",
    ] {
        let (status, _, body) = get(pool, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        an_empty_value_is_no_filter,
        a_nul_byte_in_a_filter_or_search_is_400,
        a_bad_filter_is_400_naming_the_param,
        orm_lookups_filter,
        a_backend_owns_unknown_lookups,
        a_typo_lookup_is_400_with_a_backend,
        a_like_lookup_on_a_number_is_400,
        json_paths_filter_only_when_declared,
    ],
}

/// A nullable cursor column is refused when the ViewSet is built.
#[test]
#[should_panic(expected = "is nullable")]
fn a_nullable_cursor_column_is_refused_at_build_time() {
    let _ = rustango::api::viewset::ViewSet::for_model(
        Item::SCHEMA,
        &["id", "name", "category_id", "created_at", "price"],
    )
    .cursor_pagination("category_id");
}

/// A JSON path must start at a JSON field and avoid lookup names.
#[test]
fn a_bad_json_path_is_refused_at_build_time() {
    use rustango::api::viewset::ViewSet;
    for (path, as_, want) in [
        ("name__x", JsonAs::String, "has no JSON field"),
        ("meta__gt", JsonAs::Number, "looks like a lookup"),
        ("meta__a__b", JsonAs::Json, "declare JsonAs::String"),
    ] {
        let r = std::panic::catch_unwind(|| {
            ViewSet::for_model(Item::SCHEMA, &["id"]).filter_json_paths(&[(path, as_)])
        });
        let msg = match r {
            Ok(_) => panic!("{path}: not refused"),
            Err(p) => p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_default(),
        };
        assert!(msg.contains(want), "{path}: {msg}");
    }
}
