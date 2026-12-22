//! Backing test for `docs/admin.md` — the custom page inside the admin frame.
//! The page's other Rust examples are untested; their number may only shrink.

#![cfg(all(feature = "sqlite", feature = "admin"))]

#[path = "docs_compile/admin_frame.rs"]
mod example;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use rustango::sql::Pool;
use rustango::Model;
use tower::ServiceExt as _;

/// The page's Rust examples that nothing compiles.
const UNTESTED: usize = 9;

#[derive(Model, Debug, Clone)]
#[rustango(table = "posts", app = "admin_frame_doc")]
#[allow(dead_code)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
}

fn fences(page: &str) -> Vec<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs")
        .join(page);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{page}: {e}"));
    text.split("```rust\n")
        .skip(1)
        .map(|rest| rest.split("```").next().unwrap_or_default().to_owned())
        .collect()
}

/// Each language shows the code this test compiles.
#[test]
fn every_language_shows_the_compiled_example() {
    for page in ["admin.md", "de/admin.md", "es/admin.md", "fr/admin.md"] {
        let shown = fences(page)
            .into_iter()
            .find(|f| f.contains("AdminViewCtx"));
        assert_eq!(
            shown.as_deref(),
            Some(include_str!("docs_compile/admin_frame.rs")),
            "{page}"
        );
    }
}

#[test]
fn the_page_gains_no_untested_example() {
    let untested = fences("admin.md").len() - 1;
    assert!(
        untested <= UNTESTED,
        "{untested} untested, at most {UNTESTED}"
    );
}

#[tokio::test]
async fn the_example_renders_for_who_may_publish() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    for (perms, button) in [
        (vec!["posts.view"], false),
        (vec!["posts.view", "posts.publish"], true),
    ] {
        let app = rustango::admin::Builder::new(pool.clone())
            .admin_prefix("")
            .with_user_perms(perms.into_iter().map(str::to_owned))
            .build();
        let req = Request::get("/posts/stats").body(Body::empty()).unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&bytes);
        assert!(body.contains("42 posts, 3 drafts"), "{body}");
        assert!(body.contains("<h1>Post statistics</h1>"), "{body}");
        let form = r#"<form method="post" action="/posts/publish-all">"#;
        assert_eq!(body.contains(form), button, "{body}");
    }
}
