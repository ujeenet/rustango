//! Allocation guards for helpers that run on every request or render.
//! The counter is process-wide, so each test holds `SERIAL` while it counts.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static GLOBAL: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Allocations `f` makes, and its result.
fn allocs<R>(f: impl FnOnce() -> R) -> (usize, R) {
    let region = Region::new(GLOBAL);
    let out = f();
    let stats = region.change();
    (stats.allocations + stats.reallocations, out)
}

/// Locale, key, params and the expected text.
type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], &'a str);

#[test]
fn translate_allocates_only_its_result() {
    use rustango::i18n::{Locale, Translator};
    let _serial = serial();
    let en = HashMap::from([
        ("hello".to_owned(), "Hello".to_owned()),
        ("greet".to_owned(), "Hi, {name}!".to_owned()),
    ]);
    let fr = HashMap::from([("hello".to_owned(), "Bonjour".to_owned())]);
    let t = Translator::new(Locale::new("en"))
        .add_locale(Locale::new("en"), en)
        .add_locale(Locale::new("fr"), fr);
    let cases: [Case; 5] = [
        ("en", "hello", &[], "Hello"),
        ("fr", "hello", &[], "Bonjour"),
        ("fr-ca", "hello", &[], "Bonjour"),
        ("en", "greet", &[("name", "Ann")], "Hi, Ann!"),
        ("de", "missing", &[], "missing"),
    ];
    for (locale, key, params, want) in cases {
        let (n, got) = allocs(|| t.translate(locale, key, params));
        assert_eq!(got, want);
        assert_eq!(n, 1, "translate({locale}, {key}) allocated {n} times");
    }
}

#[cfg(feature = "template_views")]
#[test]
fn dictsort_copies_only_the_list() {
    let _serial = serial();
    let list = serde_json::Value::Array(
        (0..200)
            .map(|i| serde_json::json!({ "name": format!("n{:03}", (i * 7919) % 200) }))
            .collect(),
    );
    let args = HashMap::from([("key".to_owned(), serde_json::json!("name"))]);
    let (copy, _) = allocs(|| list.clone());
    for name in ["dictsort", "dictsortreversed"] {
        let filter = rustango::templates::default_filters::FILTERS
            .iter()
            .find_map(|&(n, f)| (n == name).then_some(f))
            .unwrap();
        let (n, _) = allocs(|| filter(&list, &args).unwrap());
        // One more for the sort's merge buffer.
        assert!(
            n <= copy + 1,
            "{name}: {n} allocations, the list copy is {copy}"
        );
    }
}

#[cfg(any(feature = "sessions", feature = "jwt", feature = "tenancy"))]
/// A typed read deserializes in place, no copy of the stored value first.
fn typed_read_costs_one_decode(
    get: impl FnOnce() -> Option<Vec<String>>,
    stored: &serde_json::Value,
) {
    use serde::Deserialize as _;
    let _serial = serial();
    let (decoding, _) = allocs(|| Vec::<String>::deserialize(stored).unwrap());
    let (reading, got) = allocs(get);
    assert_eq!(got.as_deref().map(<[String]>::len), Some(8));
    assert_eq!(
        reading, decoding,
        "a read made {reading} allocations, decoding alone {decoding}"
    );
}

#[cfg(any(feature = "sessions", feature = "jwt", feature = "tenancy"))]
fn tags() -> serde_json::Value {
    serde_json::json!(vec!["tag"; 8])
}

#[cfg(feature = "sessions")]
#[test]
fn session_get_decodes_in_place() {
    let mut s = rustango::auth::session_store::Session::new();
    s.set("tags", tags());
    typed_read_costs_one_decode(|| s.get("tags"), &tags());
}

#[cfg(feature = "jwt")]
#[test]
fn jwt_claim_get_decodes_in_place() {
    let mut c = rustango::auth::jwt::Claims::empty();
    c.set("tags", tags());
    typed_read_costs_one_decode(|| c.get("tags"), &tags());
}

#[cfg(feature = "tenancy")]
#[test]
fn jwt_custom_claim_decodes_in_place() {
    let c = rustango::tenancy::jwt_lifecycle::JwtClaims::__new(
        1,
        0,
        0,
        String::new(),
        rustango::tenancy::jwt_lifecycle::TokenType::Access,
        serde_json::Map::from_iter([("tags".to_owned(), tags())]),
    );
    typed_read_costs_one_decode(|| c.get_custom("tags"), &tags());
}

/// Allocations of one request through `app`, after a warm-up one.
#[cfg(feature = "_http_layers")]
fn request_allocs(app: axum::Router) -> usize {
    use tower::ServiceExt as _;
    let app = app.with_state::<()>(());
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let call = || {
        let req = axum::http::Request::builder()
            .uri("/")
            .body(axum::body::Body::empty())
            .unwrap();
        rt.block_on(app.clone().oneshot(req)).unwrap()
    };
    drop(call());
    allocs(call).0
}

/// With no subscriber listening, the request span adds no allocation.
#[cfg(feature = "_http_layers")]
#[test]
fn a_disabled_request_span_allocates_nothing() {
    use axum::routing::get;
    let _serial = serial();
    let app = || axum::Router::new().route("/", get(|| async { "ok" }));
    // Every `Router::layer` costs axum a boxed clone and a boxed future.
    let bare = request_allocs(app().layer(tower::layer::util::Identity::new()));
    let traced =
        request_allocs(app().layer(rustango::middleware::tracing_layer::TracingLayer::new()));
    assert_eq!(
        traced,
        bare,
        "the span layer allocated {} times",
        traced - bare
    );
}

/// The access log costs its tenant slot and no boxed future or service clone.
#[cfg(feature = "_http_layers")]
#[test]
fn the_access_log_allocates_only_its_tenant_slot() {
    use axum::routing::get;
    use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt as _};
    let _serial = serial();
    let app = || axum::Router::new().route("/", get(|| async { "ok" }));
    let bare = request_allocs(app().layer(tower::layer::util::Identity::new()));
    let logged = request_allocs(app().access_log(AccessLogLayer::default()));
    assert_eq!(
        logged,
        bare + 1,
        "the access log allocated {logged} vs {bare}"
    );
}

/// Allocations and bytes of one `GET /plaintext` through `app`, after a warm-up.
#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
fn plaintext_cost(app: axum::Router, rt: &tokio::runtime::Runtime) -> (usize, usize) {
    use tower::ServiceExt as _;
    let call = || {
        let req = axum::http::Request::builder()
            .uri("/plaintext")
            .header("host", "localhost")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = rt.block_on(app.clone().oneshot(req)).unwrap();
        assert_eq!(res.status(), 200);
        res
    };
    drop(call());
    let region = Region::new(GLOBAL);
    drop(call());
    let s = region.change();
    (s.allocations + s.reallocations, s.bytes_allocated)
}

/// The `Cli` middleware stack's per-request cost over a bare router: its
/// layers share two `Router::layer` calls, and none boxes per request.
#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
#[test]
fn the_cli_stack_allocation_budget() {
    use axum::routing::get;
    let _serial = serial();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let routes = || axum::Router::new().route("/plaintext", get(|| async { "Hello, World!" }));
    let pool = rt
        .block_on(rustango::sql::Pool::connect("sqlite::memory:"))
        .unwrap();
    let served = rustango::manage::Cli::new()
        .with_settings(&rustango::config::Settings::default())
        .api(routes())
        .__served_router(pool)
        .unwrap();
    let (bare, bare_bytes) = plaintext_cost(routes(), &rt);
    let (stack, stack_bytes) = plaintext_cost(served, &rt);
    let (extra, extra_bytes) = (stack - bare, stack_bytes - bare_bytes);
    // 26 today; 85 when each layer had its own `Router::layer` or `from_fn`.
    assert!(
        extra <= 30,
        "the Cli stack allocated {extra} times ({extra_bytes} bytes) per request"
    );
}
