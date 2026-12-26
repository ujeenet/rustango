//! `Cli::with_health()` must mount `/health` and `/ready` on every
//! serving path, not only Postgres.
//!
//! ## Why this does not search source text
//!
//! `runserver` has **three** serving paths: Postgres, non-Postgres, and
//! the `!pg_scheme` fallback *inside* the Postgres arm, taken by a
//! multi-backend build on a `sqlite://` or `mysql://` URL. A search of the
//! source text for the mount is fooled by a match in another arm, by a
//! comment naming the same functions, or by a slice that misses the third
//! path. **The property is that a request gets a 200.**
//!
//! So the behaviour is pinned where behaviour lives — a unit test
//! in `manage.rs` (`assemble_app_tests`) builds the router and asks it
//! for `/health`. All three paths assemble through one function, so one
//! property test covers them by construction.
//!
//! What is left here is the *structural* invariant that makes that
//! true: every serving path goes through that one assembly. A fourth
//! path with its own hand-rolled router would pass the property test
//! and 404 in production, so it is checked, and checked as what it is.

#![cfg(all(feature = "admin", feature = "sqlite"))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rustango::sql::Pool;
use tower::ServiceExt;

/// Drop `//` comments so a search sees code, not prose.
fn code_only(src: &str) -> String {
    src.lines()
        .map(|l| match l.find("//") {
            Some(i) => &l[..i],
            None => l,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The body of `Cli::<name>`, comments removed.
///
/// Bounded by the next `async fn` rather than by a `#[cfg]` marker:
/// anchoring on a `cfg` is what made v3 blind to the path nested inside
/// one. The receiver is not part of the anchor.
fn fn_body(name: &str) -> String {
    let src = include_str!("../src/manage/cli.rs");
    let start = ["(", "<"]
        .iter()
        .find_map(|open| src.find(&format!("async fn {name}{open}")))
        .unwrap_or_else(|| panic!("Cli::{name} exists"));
    let rest = &src[start..];
    let end = rest[1..]
        .find("\n    async fn ")
        .map_or(rest.len(), |i| i + 1);
    code_only(&rest[..end])
}

/// `Cli::serve` (`runserver`, and `run-workers` with the web role) and the
/// boot helper its paths hand over to.
fn runserver_body() -> String {
    format!("{}\n{}", fn_body("serve"), fn_body("serve_after_boot"))
}

/// Every serving path assembles its router in one place.
///
/// A serving path is one that binds a listener. If some path binds
/// without having called `assemble_app`, it is building its own router
/// and the next step it forgets will be silent.
#[test]
fn every_serving_path_goes_through_one_assembly() {
    let body = runserver_body();

    let first_bind = body.find("bind_announced(");
    let first_assembly = body.find("self.assemble_app(");

    assert!(
        first_bind.is_some(),
        "found no listener bind in `runserver`, so this test is reading the \
         wrong text — fix the markers before trusting a pass.\n\n{body}"
    );
    // One assembly before every bind serves them all; a router built
    // anywhere else in these paths is the drift.
    assert!(
        first_assembly.is_some_and(|a| Some(a) < first_bind) && !body.contains("Router::new("),
        "`runserver` binds a listener before calling `assemble_app`, or \
         builds a router of its own. A serving path that assembles its own \
         router will drift from the others — that is #1457, where one of \
         three paths never mounted the health endpoints and stayed 404 \
         through the first fix. Route the new path through `assemble_app`.\n\n{body}"
    );
}

/// And the health merge lives only in that assembly.
///
/// Re-inlining it into an arm would satisfy the count above while
/// putting the drift back.
#[test]
fn the_health_merge_is_not_duplicated_across_arms() {
    let src = code_only(include_str!("../src/manage/cli.rs"));
    let merges = src.matches("health::health_router(").count();
    assert_eq!(
        merges, 1,
        "`health_router` is merged in {merges} places. One per serving path \
         is how #1457 happened: the fix reached two of the three. It belongs \
         in `assemble_app` only."
    );
}

// ---------------------------------------------------------------------
// Preconditions, not the guard.
//
// These prove `health_router` works when built from a `Pool` enum rather
// than a driver-typed pool, which the single mount relies on. They cannot
// fail on the missing mount itself: they never go near `runserver`. Labelled so
// nobody reads a green here as "the mount works".
// ---------------------------------------------------------------------

async fn health_app() -> axum::Router {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite");
    rustango::http::health::health_router(pool)
}

#[tokio::test]
async fn precondition_health_router_builds_from_a_sqlite_pool() {
    let app = health_app().await;
    let res = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("request");
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn precondition_ready_builds_from_a_sqlite_pool() {
    let app = health_app().await;
    let res = app
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("request");
    assert_eq!(res.status(), StatusCode::OK);
}
