# OpenAPI

This builds an OpenAPI document, the machine-readable description of your REST API, from your serializers and ViewSets, and serves it with Swagger UI and Redoc. Cargo feature: `openapi`; other names: Swagger, API docs, API schema, client generation.

## When to use

- Use it to give people or tools a description of your API.
- Don't write the JSON by hand: it would not follow your code.

## Cargo feature

`openapi` (in `batteries`). The ViewSet part also needs `admin`.

## Example

```rust
use rustango::api::openapi::router::openapi_router;
use rustango::api::openapi::{OpenApiSchema, OpenApiSpec, SecurityScheme};
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::prelude::*;
use rustango::testkit::client::TestClient;
use rustango::Serializer;

#[derive(Model, Debug, Clone)]
#[rustango(table = "posts")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub title: String,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    pub title: String,
}

#[tokio::main]
async fn main() {
    let mut spec = OpenApiSpec::new("Blog API", "1.0.0")
        .add_security_scheme("bearerAuth", SecurityScheme::bearer("JWT"))
        .add_schema("Post", PostSerializer::openapi_schema());
    let posts = ViewSet::for_model(Post::SCHEMA, &["id", "title"]).read_only();
    for (path, item) in posts.openapi_paths("/api/posts", "Post") {
        spec = spec.add_path(path, item);
    }
    // Adds /openapi.json, /docs (Swagger UI) and /redoc.
    let app = axum::Router::new().merge(openapi_router(spec));

    let doc = TestClient::new(app).get("/openapi.json").send().await;
    assert!(doc.json_value()["paths"]["/api/posts"]["get"].is_object());
}
```

## Options

- `.description(..)`, `.server(url, name)`, `.require_security("bearerAuth", [])`.
- `Schema::object().property("a", Schema::integer()).required(["a"])` describes your own types.
- `.openapi_error_format(ErrorFormat::ProblemDetails)` on the ViewSet, when the app answers errors in that format.

## Errors

None at run time.

## Traps

- Build the paths from the same ViewSet value you mount. A second, different one makes the document wrong.
- The three routes are public. Put your login layer in front if the API is private.
- The Swagger and Redoc pages load their scripts from a CDN, so a strict CSP or an offline network blocks them.

## Full guide

[OpenAPI](https://github.com/ujeenet/rustango/blob/main/docs/openapi.md)
