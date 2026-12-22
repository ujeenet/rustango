//! Backing test for `docs/architecture.md`: its example, compiled and run.
//! One request goes through urls, view, service and model.
#![cfg(all(feature = "sqlite", feature = "testkit", feature = "_axum"))]

#[path = "support/doc_snippet.rs"]
mod doc_snippet;

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use rustango::prelude::*;
use rustango::sql::Pool;
use tower::ServiceExt as _;

#[rustfmt::skip]
mod blog {
    pub mod models {
        // doc-snippet:start
        use rustango::prelude::*;

        #[derive(Model, Clone, Debug)]
        #[rustango(table = "posts", display = "title")]
        pub struct Post {
            #[rustango(primary_key)]
            pub id: Auto<i64>,
            #[rustango(max_length = 200)]
            pub title: String,
            pub body: String,
            #[rustango(max_length = 20, default = "'draft'")]
            pub status: String,   // draft | published
        }
        // doc-snippet:end
    }

    pub mod services {
        // doc-snippet:start
        use rustango::prelude::*;
        use rustango::sql::{ExecError, Pool};

        use super::models::Post;

        pub enum PublishError {
            NotFound,
            EmptyBody,
            Database(ExecError),
        }

        /// The rule: a post with no text cannot go live.
        pub async fn publish(pool: &Pool, id: i64) -> Result<Post, PublishError> {
            let found = Post::objects()
                .where_(Post::id.eq(id))
                .first(pool)
                .await
                .map_err(PublishError::Database)?;
            let mut post = found.ok_or(PublishError::NotFound)?;
            if post.body.trim().is_empty() {
                return Err(PublishError::EmptyBody);
            }
            post.status = "published".to_owned();
            post.save(pool).await.map_err(PublishError::Database)?;
            Ok(post)
        }
        // doc-snippet:end
    }

    pub mod views {
        // doc-snippet:start
        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use axum::Json;
        use rustango::http::api_errors::ApiError;
        use rustango::sql::Pool;
        use serde_json::{json, Value};

        use super::services::{self, PublishError};

        pub async fn publish(
            State(pool): State<Pool>,
            Path(id): Path<i64>,
        ) -> Result<Json<Value>, ApiError> {
            match services::publish(&pool, id).await {
                Ok(post) => Ok(Json(json!({ "title": post.title, "status": post.status }))),
                Err(PublishError::NotFound) => Err(ApiError::not_found("no such post")),
                Err(PublishError::EmptyBody) => Err(ApiError::validation("write some text first")),
                // The details go to the log. The client only sees "500".
                Err(PublishError::Database(e)) => Err(ApiError::logged(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "publish a post",
                    e,
                )),
            }
        }
        // doc-snippet:end
    }

    pub mod urls {
        // doc-snippet:start
        use axum::routing::post;
        use axum::Router;
        use rustango::sql::Pool;

        use super::views;

        pub fn post_routes(pool: Pool) -> Router {
            Router::new()
                .route("/posts/{id}/publish", post(views::publish))
                .with_state(pool)
        }
        // doc-snippet:end
    }
}

use blog::models::Post;

#[test]
fn the_page_publishes_the_compiled_snippets() {
    doc_snippet::assert_published_in_english(
        include_str!("architecture_doc.rs"),
        "architecture.md",
    );
}

async fn publish(pool: &Pool, id: i64) -> (u16, serde_json::Value) {
    let request = Request::post(format!("/posts/{id}/publish"))
        .body(Body::empty())
        .unwrap();
    let answer = blog::urls::post_routes(pool.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = answer.status().as_u16();
    let body = answer.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

/// The three answers the page shows, and what the table holds after them.
#[tokio::test]
async fn one_request_through_all_layers() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    rustango::testkit::create_tables_for::<Post>(&pool)
        .await
        .unwrap();
    for body in ["Hello, world", "  "] {
        let mut post = Post {
            id: Auto::default(),
            title: "Hello".into(),
            body: body.into(),
            status: "draft".into(),
        };
        post.save(&pool).await.unwrap();
    }

    let page = include_str!("../../../docs/architecture.md");
    for (id, status) in [(1, 200), (2, 422), (99, 404)] {
        let (got, json) = publish(&pool, id).await;
        assert_eq!(got, status, "{json}");
        let shown = format!("{status} {json}");
        assert!(page.contains(&shown), "the page does not show: {shown}");
    }

    let live = Post::objects()
        .where_(Post::status.eq("published"))
        .fetch(&pool)
        .await
        .unwrap();
    assert_eq!(live.len(), 1, "only the post with a text went live");
}
