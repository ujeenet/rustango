# ViewSets

A ViewSet turns a model into a JSON REST API: list, create, read, update and delete, with filters, search, sorting and pages. Cargo feature: `admin` (it brings the ViewSet module); other names: REST API, CRUD endpoints, resource controller, API view.

## When to use

- Use it for JSON endpoints over one model.
- Don't write five handlers by hand for the same thing.
- For a "publish" route, rows under a parent, or many deletes in one call see [ViewSet routes](viewset-routes.md).
- For HTML pages use [HTML views](html-views.md). For a table without a struct use [dynamic models](dynamic-models.md).

## Cargo feature

`admin` (in `batteries`). Permission codenames also need `tenancy`.

## Example

```rust
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::testkit::client::TestClient;
use serde_json::json;

#[derive(Model, Debug, Clone)]
#[rustango(table = "posts")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    rustango::testkit::create_tables_for::<Post>(&pool).await?;

    let api: axum::Router = ViewSet::for_model(Post::SCHEMA, &["id", "title"])
        .filter_fields(&["title"])
        .search_fields(&["title"])
        .page_size(20)
        .allow_anonymous() // anyone may write: only for this example
        .router("/api/posts", pool);

    let client = TestClient::new(api);
    let made = client.post("/api/posts").json(&json!({"title": "Hi"})).send().await;
    assert_eq!(made.status, 201);
    let list = client.get("/api/posts?title__icontains=h").send().await;
    assert_eq!(list.json_value()["count"], 1);
    Ok(())
}
```

## Options

- `.serializer::<S>()`: shape and validate the JSON, see [serializers](serializers.md).
- `.permissions_for_model::<Post>()` with `.tenant_router("/api/posts")`: needs `posts.view`, `posts.add`, `posts.change`, `posts.delete`.
- `.read_only()`, `.without(WriteAction::Destroy)`, `.cursor_pagination("id")`, `.ordering(&[("id", true)])` (true = newest first), `.throttle_all(60, 60)` (per mount path and signed-in user, else per IP; without `tenancy` only a `SessionLayer` login is a user; `ViewSetThrottle::with_key(ThrottleKey::Ip)` for IP only).
- `.strict_bodies(true)`: an unknown key is a 400. `.filter_json_paths(..)`: filter inside a JSON column. `.filter_backend(..)`: your own `WHERE`.

## Errors

- JSON `{"error", "message", "status"}`: 400 bad filter or body, 403 missing permission, 404, 415 not JSON, 422 validation with a `details` map, 429 too many requests, 503 with `Retry-After` for a lost conflict.

## Traps

- It panics when you mount it if writes have no permissions and you did not say `allow_anonymous()` or `read_only()`.
- Reads are public unless you set permissions.
- The field list is also the list of fields a body may write. Leave out what the server owns, such as `author_id`.
- `page_size` in the URL stops at 100 (`max_page_size`), and `count` costs one query (`count(false)`).

## Full guide

[ViewSets](https://github.com/ujeenet/rustango/blob/main/docs/viewsets.md)
