//! `#[derive(ViewSet)]` with `permissions(...)` must compile outside rustango:
//! `ViewSetPerms` is non_exhaustive, so the derive cannot emit a struct literal.

#![cfg(feature = "admin")]

use rustango::sql::Auto;
use rustango::{Model, ViewSet};

#[derive(Model, Clone)]
#[rustango(table = "vs_perms_post")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

#[derive(ViewSet)]
#[viewset(
    model = Post,
    fields = "id, title",
    permissions(
        list = "post.view",
        retrieve = "post.view",
        create = "post.add",
        update = "post.change",
        destroy = "post.delete",
    ),
)]
pub struct PostViewSet;

// Compile-only: never called.
#[allow(dead_code)]
fn _router(pool: rustango::sql::Pool) -> axum::Router {
    PostViewSet::router("/api/posts", pool)
}
