# ViewSet actions, nested routes and bulk delete

More routes on a [ViewSet](viewsets.md): a "publish" button, comments under a post, one row per user, many deletes in one call. Cargo feature: `admin`; other names: custom action, extra endpoint, sub-resource, nested resource, batch delete, upsert.

## When to use

- Use it before you write your own handler next to a ViewSet: permissions, filters, throttles and OpenAPI stay the same.
- For a plain CRUD API the [ViewSet card](viewsets.md) is enough.

## Cargo feature

`admin` (in `batteries`). Permission codenames also need `tenancy`.

## Example

```rust
use axum::http::Method;
use rustango::api::viewset::{DetailCtx, HookError, RouteAction, ViewSet};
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
    pub published: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    rustango::testkit::create_tables_for::<Post>(&pool).await?;

    let api: axum::Router = ViewSet::for_model(Post::SCHEMA, &["id", "published"])
        .allow_anonymous() // only for this example; else RouteAction::perms([..])
        .detail_action(RouteAction::new("publish", Method::POST), |mut ctx: DetailCtx<Post>| async move {
            ctx.in_tx(|row, tx| Box::pin(async move { // locks the row, commits on Ok
                row.published = true;
                row.save_on(&mut *tx).await?;
                Ok(())
            })).await?;
            Ok::<_, HookError>(axum::Json(json!({"published": true})))
        })
        .bulk_destroy(100)
        .router("/api/posts", pool);

    let client = TestClient::new(api);
    client.post("/api/posts").json(&json!({"published": false})).send().await;
    assert_eq!(client.post("/api/posts/1/publish").send().await.status, 200);
    assert_eq!(client.delete("/api/posts?id__in=1").send().await.status, 204);
    Ok(())
}
```

## Options

- `.list_action(..)`: a route on the list; `ctx.queryset()` holds only the rows this caller may see.
- `RouteAction`: `.perms([..])`, `.perms_any([..])`, `.public()` (GET only), `.object_action("hook")`, `.throttle(..)`, `.request::<T>()`, `.response::<T>()`.
- `.nested_under(Nested::new(Post::SCHEMA, "post").parent_unfiltered())` with the prefix `/api/posts/{post_id}/comments`.
- `.lookup_field("slug")`, `.upsert_on_put()`, `.singleton()` (one row per user), `.write_hooks(..)` (your code in the same transaction).

## Errors

- 404: the row or the parent is missing or hidden. 403: a permission or hook said no. 409: other rows still point at it. 413: more keys than the throttle allows.
- Bulk delete is all or nothing: one missing key is a 404 and nothing is deleted.

## Traps

- A wrong setup panics when you mount it, with the fix in the message: a write action without permissions, a hook name nobody registered.
- A list action hides a row whose `lookup_field` value is the action's name.

## Full guide

[Custom actions beyond CRUD](https://github.com/ujeenet/rustango/blob/main/docs/viewsets.md#custom-actions-beyond-crud)
