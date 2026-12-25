# Errors and request bodies

This gives every error of your API one JSON shape, and gives you extractors (`Json`, `Form`, `Query`, `Path`) whose errors use that shape too. The extractors need the cargo feature `admin` or `template_views`, the rest is part of the core; other names: `ApiError`, problem+json, RFC 7807, validation errors, exception handler.

## When to use

- Return `Result<_, ApiError>` from every API handler.
- Take `rustango::http::Json` instead of `axum::Json`, or a broken body answers in plain text.

## Cargo feature

`admin` or `template_views` (both on by default) for the extractors.

## Example

```rust
use axum::http::StatusCode;
use rustango::http::api_errors::ApiError;
use rustango::http::error_format::{ErrorFormat, ErrorFormatRouterExt};
use rustango::http::{Json, Path};
use rustango::testkit::client::TestClient;
use serde_json::{json, Value};

#[derive(serde::Deserialize)]
struct NewNote {
    title: String,
}

async fn update(Path(id): Path<i64>, Json(note): Json<NewNote>) -> Result<Json<Value>, ApiError> {
    if id == 0 {
        return Err(ApiError::not_found("no such note"));
    }
    // A cause you must not show: it goes to the log, the client gets a general text.
    let file: Result<i64, std::io::Error> = Ok(id);
    let id = file.map_err(|e| ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "save", e))?;
    Ok(Json(json!({"id": id, "title": note.title})))
}

#[tokio::main]
async fn main() {
    // With `Cli`: Cli::new().error_format(..), or [errors] format = "problem".
    let app = axum::Router::new()
        .route("/notes/{id}", axum::routing::put(update))
        .error_format(ErrorFormat::ProblemDetails);
    let client = TestClient::new(app);

    let missing = client.put("/notes/0").json(&json!({"title": "x"})).send().await;
    assert_eq!(missing.json_value()["detail"], "no such note");
    let bad = client.put("/notes/1").json(&json!({})).send().await;
    assert_eq!((bad.status, &bad.json_value()["status"]), (422, &json!(422)));
}
```

## Options

- `ErrorFormat::Rustango` (default): `{"error", "message", "status", "details"}`. `ProblemDetails`: RFC 7807. `ErrorFormat::custom(renderer)`: your own.
- `.with_retry_after(30)` sends `Retry-After`.
- `ApiError::unavailable("back at 10:00", 600)`: a 503 whose text the client gets. Every other 5xx text goes to the log only.
- `RustangoResult<T>`: `?` works on every error of the framework.
- HTML error pages: on for page loads in a browser. `[errors] enabled = true` adds htmx fragments, `false` turns them off.

## Errors

- 400 broken JSON, 413 too large, 415 wrong type, 422 a missing or wrong field.
- `?` on a database call in a `RustangoResult` handler: no row 404, a duplicate 409, a lost conflict 503 with `Retry-After`, the rest 500. By hand: `e.is_not_found()`, `e.is_unique_violation()`.
- All codes: `ErrorCode::ALL`. Make one with `ApiError::from_code(ErrorCode::Conflict, "taken")`; your own code with `ApiError::new`. More codes can come, so keep a `_` arm.

## Traps

- Never send `e.to_string()` of a database error in a 4xx. A 5xx text goes to the log only.
- A handler that returns a bare `StatusCode` or a plain text is not changed: only `ApiError` gets the format.
- `rustango::http::Json` and `axum::Json` have the same name. Check the import.

## Full guide

[Errors](https://github.com/ujeenet/rustango/blob/main/docs/api-conventions.md#errors)
