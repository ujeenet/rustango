//! Backing test for `docs/api-conventions.md` — the handler, the one error
//! format (both built-in bodies, a custom renderer), the extractors, and the
//! builder examples. No database.

/// Always compiled, so a build without the features says it asserted nothing.
#[test]
fn feature_summary() {
    let on = cfg!(all(feature = "admin", feature = "email"));
    println!(
        "api-conventions guard: admin+email = {on} — {} assertion(s) active",
        usize::from(on) * 5
    );
}

#[cfg(all(feature = "admin", feature = "email"))]
mod gated {
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Request, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, put};
    use axum::Router;
    use rustango::http::api_errors::ApiError;
    use rustango::http::error_format::{
        ErrorContext, ErrorFormat, ErrorFormatRouterExt, ErrorRenderer,
    };
    use rustango::http::{Json, Path};
    use serde::{Deserialize, Serialize};
    use tower::ServiceExt as _;

    #[derive(Deserialize)]
    struct NewPost {
        title: String,
    }

    #[derive(Serialize)]
    struct Post {
        id: i64,
        title: String,
    }

    /// The page's extractor example, with a body.
    async fn update(
        Path(id): Path<i64>,
        Json(body): Json<NewPost>,
    ) -> Result<Json<Post>, ApiError> {
        if body.title.is_empty() {
            return Err(ApiError::not_found("no such post"));
        }
        Ok(Json(Post {
            id,
            title: body.title,
        }))
    }

    /// The page's handler example: `logged` keeps the cause out of the body.
    async fn handler() -> Result<Json<Post>, ApiError> {
        let found: Result<Option<Post>, &str> = Err("connection refused at 10.0.0.5");
        let post = found
            .map_err(|e| ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "load post", e))?
            .ok_or_else(|| ApiError::not_found("no such post"))?;
        Ok(Json(post))
    }

    fn routes() -> Router {
        Router::new()
            .route("/posts/{id}", put(update))
            .route("/load", get(handler))
    }

    async fn send(
        app: Router,
        method: &str,
        uri: &str,
        body: &str,
    ) -> (StatusCode, String, String) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let ct = res
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let bytes = to_bytes(res.into_body(), 1 << 16).await.unwrap();
        (status, ct, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// The two bodies the page prints for an unknown path.
    #[tokio::test]
    async fn the_unknown_path_bodies_match_the_page() {
        let (s, ct, body) = send(
            routes().error_format(ErrorFormat::Rustango),
            "GET",
            "/nope",
            "",
        )
        .await;
        assert_eq!(
            (s, ct.as_str()),
            (StatusCode::NOT_FOUND, "application/json")
        );
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v, page_body("Rustango "));

        let (s, ct, body) = send(
            routes().error_format(ErrorFormat::ProblemDetails),
            "GET",
            "/nope?t=x",
            "",
        )
        .await;
        assert_eq!(
            (s, ct.as_str()),
            (StatusCode::NOT_FOUND, "application/problem+json")
        );
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v, page_body("ProblemDetails "));
    }

    /// The JSON body the page prints on the line for `format`.
    fn page_body(format: &str) -> serde_json::Value {
        let page = include_str!("../../../docs/api-conventions.md");
        let line = page
            .lines()
            .find(|l| l.starts_with(format) && l.contains(" 404 "))
            .unwrap_or_else(|| panic!("no `{format}` line on the page"));
        serde_json::from_str(&line[line.find('{').expect("a JSON body")..]).expect("page JSON")
    }

    /// A bad body through `rustango::http::Json` is an error in the format.
    #[tokio::test]
    async fn the_extractors_reject_in_the_format() {
        let app = routes().error_format(ErrorFormat::ProblemDetails);
        let (s, ct, _) = send(app.clone(), "PUT", "/posts/1", "{not json").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(ct, "application/problem+json");
        let (s, _, body) = send(app, "PUT", "/posts/7", r#"{"title":"hi"}"#).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            body, r#"{"id":7,"title":"hi"}"#,
            "Json as a response, same bytes as axum's"
        );
    }

    struct PlainText;

    impl ErrorRenderer for PlainText {
        fn render(&self, err: &ApiError, _cx: &ErrorContext<'_>) -> Response {
            format!("{} {}", err.code(), err.message()).into_response()
        }
    }

    /// The page's custom renderer; a 5xx message stays the fixed text.
    #[tokio::test]
    async fn the_custom_renderer_example_renders() {
        let app = routes().error_format(ErrorFormat::custom(PlainText));
        let (s, ct, body) = send(app.clone(), "GET", "/nope", "").await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert!(ct.starts_with("text/plain"), "{ct}");
        assert_eq!(body, "not_found not found");
        let (s, _, body) = send(app, "GET", "/load", "").await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            !body.contains("10.0.0.5"),
            "the cause must not reach the client: {body}"
        );
    }

    /// `status()`, `code()`, `message()` and `details()`.
    #[test]
    fn api_error_accessors() {
        let e = ApiError::bad_request("bad").with_details(serde_json::json!({"field": "title"}));
        assert_eq!(e.status(), StatusCode::BAD_REQUEST);
        assert_eq!(e.message(), "bad");
        assert_eq!(e.details().unwrap()["field"], "title");
        assert!(!e.code().is_empty());
        assert!("problem".parse::<ErrorFormat>().is_ok());
        assert!("rustango".parse::<ErrorFormat>().is_ok());
        assert!(
            "xml".parse::<ErrorFormat>().is_err(),
            "an unknown format refuses"
        );
    }

    /// The builder examples at the end of the page compile as written.
    #[test]
    fn the_builder_examples_compile() {
        use rustango::email::Email;
        use rustango::middleware::security_headers::SecurityHeadersLayer;

        let _l = SecurityHeadersLayer::strict()
            .csp("default-src 'self'".to_owned())
            .header("x-extra", "v");
        let mut e = Email::new()
            .to("ada@example.com")
            .subject("Welcome")
            .body("Hello");
        e.html_body = Some("<p>Hello</p>".into());
        assert!(e.html_body.is_some());
    }
}
