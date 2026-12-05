//! Project views — the request handlers this project mounts.

use axum::response::Html;

pub async fn index() -> Html<&'static str> {
    Html(
        "<!doctype html>\n\
         <title>rustango app</title>\n\
         <h1>Hello from Rustango!</h1>\n\
         <p>The auto-admin is at <a href=\"/__admin\">/__admin</a>.</p>",
    )
}

pub async fn healthz() -> &'static str {
    "ok"
}
