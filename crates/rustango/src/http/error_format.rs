//! One body format for the errors the framework answers itself: an
//! unknown path, a wrong method, a rejected body, the rate limiter, a
//! panic, the timeout and the body limit.
//!
//! Such responses carry an internal tag. One layer, outermost on the
//! `Cli` and tenancy routers, renders every tagged response in the
//! chosen [`ErrorFormat`]. An untagged response, such as a handler's
//! own bare `404`, passes through untouched. Pick the format with
//! `Cli::error_format(ErrorFormat::ProblemDetails)` or
//! `[errors] format = "problem"`.

use std::sync::Arc;

use axum::http::Method;
use axum::response::Response;
#[cfg(any(feature = "manage", feature = "tenancy"))]
use axum::{
    body::HttpBody as _,
    extract::{MatchedPath, Request},
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::IntoResponse,
    Json, Router,
};

use super::api_errors::ApiError;

/// Tag on a response the framework answered: the renderer may replace
/// its body with the app's format.
#[derive(Debug, Clone)]
pub(crate) struct FrameworkError(
    // Read by the renderer, which only `Cli` and the tenancy builder mount.
    #[cfg_attr(not(any(feature = "manage", feature = "tenancy")), allow(dead_code))]
    pub(crate)  ApiError,
);

/// Response mark: a route matched, so a `404` is the handler's own.
#[cfg(any(feature = "manage", feature = "tenancy"))]
#[derive(Clone)]
struct Routed(Option<MatchedPath>);

/// The body format of framework errors.
#[derive(Clone, Default)]
#[non_exhaustive]
pub enum ErrorFormat {
    /// `{"error", "message", "status", "details"}` as `application/json`,
    /// the shape of [`ApiError`].
    #[default]
    Rustango,
    /// RFC 7807 `application/problem+json`, `type` = `about:blank`.
    ProblemDetails,
    /// The app's own renderer.
    Custom(Arc<dyn ErrorRenderer>),
}

impl ErrorFormat {
    /// [`ErrorFormat::Custom`] from a renderer.
    #[must_use]
    pub fn custom(renderer: impl ErrorRenderer) -> Self {
        Self::Custom(Arc::new(renderer))
    }

    #[cfg(any(feature = "manage", feature = "tenancy"))]
    fn renderer(&self) -> &dyn ErrorRenderer {
        match self {
            Self::Rustango => &RustangoRenderer,
            Self::ProblemDetails => &ProblemRenderer,
            Self::Custom(r) => r.as_ref(),
        }
    }
}

impl std::fmt::Debug for ErrorFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Rustango => "Rustango",
            Self::ProblemDetails => "ProblemDetails",
            Self::Custom(_) => "Custom",
        })
    }
}

/// `[errors] format`: `"rustango"` or `"problem"`.
impl std::str::FromStr for ErrorFormat {
    type Err = UnknownErrorFormat;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "rustango" => Ok(Self::Rustango),
            "problem" => Ok(Self::ProblemDetails),
            other => Err(UnknownErrorFormat(other.to_owned())),
        }
    }
}

/// An `[errors] format` value that names no format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownErrorFormat(String);

impl std::fmt::Display for UnknownErrorFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[errors] format = {:?}: expected \"rustango\" or \"problem\"",
            self.0
        )
    }
}

impl std::error::Error for UnknownErrorFormat {}

/// Renders a framework error in the app's format. The status and the
/// other headers stay the framework's; only the body and its
/// `Content-Type` come from here. New methods get defaults.
pub trait ErrorRenderer: Send + Sync + 'static {
    /// The body for `err`. A 5xx message is already the fixed text
    /// unless error disclosure is on.
    fn render(&self, err: &ApiError, cx: &ErrorContext<'_>) -> Response;

    /// Sent when [`render`](Self::render) sets no `Content-Type`.
    fn content_type(&self) -> &'static str {
        "application/json"
    }
}

/// What a renderer may know of the request. Never headers, cookies or
/// the query.
#[non_exhaustive]
pub struct ErrorContext<'a> {
    method: &'a Method,
    #[cfg_attr(not(any(feature = "manage", feature = "tenancy")), allow(dead_code))]
    path: &'a str,
    matched_route: Option<&'a str>,
    request_id: Option<&'a str>,
    accept: Option<&'a str>,
}

impl ErrorContext<'_> {
    /// The request method.
    #[must_use]
    pub fn method(&self) -> &Method {
        self.method
    }

    /// The route pattern that matched, such as `/posts/{id}`.
    #[must_use]
    pub fn matched_route(&self) -> Option<&str> {
        self.matched_route
    }

    /// The request id, when the request-id layer runs.
    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.request_id
    }

    /// The `Accept` header.
    #[must_use]
    pub fn accept(&self) -> Option<&str> {
        self.accept
    }
}

#[cfg(any(feature = "manage", feature = "tenancy"))]
struct RustangoRenderer;

#[cfg(any(feature = "manage", feature = "tenancy"))]
impl ErrorRenderer for RustangoRenderer {
    fn render(&self, err: &ApiError, _cx: &ErrorContext<'_>) -> Response {
        Json(err.to_json()).into_response()
    }
}

#[cfg(any(feature = "manage", feature = "tenancy"))]
struct ProblemRenderer;

#[cfg(any(feature = "manage", feature = "tenancy"))]
impl ErrorRenderer for ProblemRenderer {
    fn render(&self, err: &ApiError, cx: &ErrorContext<'_>) -> Response {
        // The path only: a query can carry tokens.
        crate::http::problem_details::ProblemDetails::from(err.clone())
            .with_instance(cx.path)
            .into_response()
    }

    fn content_type(&self) -> &'static str {
        "application/problem+json"
    }
}

/// Render every tagged response of `router` in `format`.
#[cfg(any(feature = "manage", feature = "tenancy"))]
pub(crate) fn render_errors(router: Router, format: ErrorFormat) -> Router {
    let format = Arc::new(format);
    router.layer(axum::middleware::from_fn(
        move |req: Request, next: Next| {
            let format = format.clone();
            async move { render(&format, req, next).await }
        },
    ))
}

#[cfg(any(feature = "manage", feature = "tenancy"))]
async fn render(format: &ErrorFormat, req: Request, next: Next) -> Response {
    // A HEAD answer has no body to render.
    if req.method() == Method::HEAD {
        return next.run(req).await;
    }
    let method = req.method().clone();
    let uri = req.uri().clone();
    let accept = req.headers().get(header::ACCEPT).cloned();
    let request_id = request_id_of(&req);
    let res = next.run(req).await;
    // An encoded body was rewritten by a layer inside; leave it.
    if res.extensions().get::<FrameworkError>().is_none()
        || res.headers().contains_key(header::CONTENT_ENCODING)
    {
        return res;
    }
    let (mut parts, _) = res.into_parts();
    let Some(FrameworkError(err)) = parts.extensions.remove::<FrameworkError>() else {
        unreachable!("checked above")
    };
    let err = err.for_client();
    let routed = parts.extensions.remove::<Routed>();
    let cx = ErrorContext {
        method: &method,
        path: uri.path(),
        matched_route: routed
            .as_ref()
            .and_then(|r| r.0.as_ref())
            .map(MatchedPath::as_str),
        request_id: request_id.as_deref(),
        accept: accept.as_ref().and_then(|v| v.to_str().ok()),
    };
    tracing::debug!(
        target: "rustango::http::errors",
        status = err.status().as_u16(),
        code = err.code(),
        method = %method,
        route = cx.matched_route.unwrap_or("-"),
        request_id = cx.request_id.unwrap_or("-"),
        "framework error"
    );
    let renderer = format.renderer();
    let (rendered, body) = renderer.render(&err, &cx).into_parts();
    super::error_pages::strip_body_headers(&mut parts.headers);
    for (name, value) in &rendered.headers {
        parts.headers.insert(name, value.clone());
    }
    if !parts.headers.contains_key(header::CONTENT_TYPE) {
        parts.headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(renderer.content_type()),
        );
    }
    Response::from_parts(parts, body)
}

#[cfg(all(feature = "_http_layers", any(feature = "manage", feature = "tenancy")))]
fn request_id_of(req: &Request) -> Option<String> {
    req.extensions()
        .get::<crate::middleware::request_id::RequestId>()
        .map(|id| id.0.clone())
        .filter(|id| !id.is_empty())
}

#[cfg(all(
    not(feature = "_http_layers"),
    any(feature = "manage", feature = "tenancy")
))]
fn request_id_of(_req: &Request) -> Option<String> {
    None
}

/// Tag `router`'s own 404 and 405: the default fallback's empty 404, and
/// a wrong method on a route (its `Allow` header kept). Call it after
/// every route is added, nested ones included. A fallback the app set
/// that answers with a body is left alone.
#[cfg(any(feature = "manage", feature = "tenancy"))]
pub(crate) fn tag_framework_fallbacks(router: Router) -> Router {
    let router = router.method_not_allowed_fallback(method_not_allowed);
    // axum refuses a route layer on a router without routes.
    let router = if router.has_routes() {
        router.route_layer(axum::middleware::from_fn(mark_routed))
    } else {
        router
    };
    router.layer(axum::middleware::map_response(tag_unmatched))
}

#[cfg(any(feature = "manage", feature = "tenancy"))]
async fn method_not_allowed() -> Response {
    tagged(
        StatusCode::METHOD_NOT_ALLOWED.into_response(),
        ApiError::from_status(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
    )
}

#[cfg(any(feature = "manage", feature = "tenancy"))]
async fn mark_routed(req: Request, next: Next) -> Response {
    let matched = req.extensions().get::<MatchedPath>().cloned();
    let mut res = next.run(req).await;
    res.extensions_mut().insert(Routed(matched));
    res
}

#[cfg(any(feature = "manage", feature = "tenancy"))]
async fn tag_unmatched(res: Response) -> Response {
    let unmatched_empty = res.status() == StatusCode::NOT_FOUND
        && res.extensions().get::<Routed>().is_none()
        && res.extensions().get::<FrameworkError>().is_none()
        && !res.headers().contains_key(header::CONTENT_TYPE)
        && res.body().size_hint().exact() == Some(0);
    if !unmatched_empty {
        return res;
    }
    tagged(res, ApiError::not_found("not found"))
}

/// The framework's `404` for a path nothing serves: empty until rendered.
#[cfg(feature = "tenancy")]
pub(crate) fn not_found_response() -> Response {
    tagged(
        StatusCode::NOT_FOUND.into_response(),
        ApiError::not_found("not found"),
    )
}

/// `res` tagged as the framework's `err`. The body stays as it is until
/// the renderer replaces it, so a router without the renderer sends what
/// it always sent.
pub(crate) fn tagged(mut res: Response, err: ApiError) -> Response {
    res.extensions_mut().insert(FrameworkError(err));
    res
}

#[cfg(all(test, any(feature = "manage", feature = "tenancy")))]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::routing::get;
    use tower::ServiceExt as _;

    async fn send(app: Router, method: &str, uri: &str, accept: Option<&str>) -> Response {
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        if let Some(a) = accept {
            req = req.header(header::ACCEPT, a);
        }
        app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    async fn json(res: Response) -> serde_json::Value {
        let bytes = to_bytes(res.into_body(), 1 << 16).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn app(format: ErrorFormat) -> Router {
        let routes = Router::new()
            .route("/posts/{id}", get(|| async { "post" }))
            .route("/own", get(|| async { StatusCode::NOT_FOUND }))
            .nest("/nested", Router::new().route("/x", get(|| async { "x" })));
        render_errors(tag_framework_fallbacks(routes), format)
    }

    #[tokio::test]
    async fn unknown_path_is_a_rustango_404() {
        let res = send(app(ErrorFormat::Rustango), "GET", "/nope", None).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "application/json");
        let v = json(res).await;
        assert_eq!(v["error"], "not_found");
        assert_eq!(v["status"], 404);
    }

    #[tokio::test]
    async fn unknown_path_is_a_problem_without_the_query() {
        let res = send(
            app(ErrorFormat::ProblemDetails),
            "GET",
            "/nope?token=secret",
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let v = json(res).await;
        assert_eq!(v["type"], "about:blank");
        assert_eq!(v["status"], 404);
        assert_eq!(v["instance"], "/nope");
        assert!(!v.to_string().contains("secret"), "{v}");
    }

    #[tokio::test]
    async fn wrong_method_keeps_allow_on_nested_routes_too() {
        for path in ["/posts/1", "/nested/x"] {
            let res = send(app(ErrorFormat::ProblemDetails), "DELETE", path, None).await;
            assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
            let allow = res.headers()[header::ALLOW].to_str().unwrap().to_owned();
            assert!(allow.contains("GET"), "{path}: {allow}");
            let v = json(res).await;
            assert_eq!(v["status"], 405, "{path}");
        }
    }

    #[tokio::test]
    async fn the_apps_own_404_is_untouched() {
        let res = send(app(ErrorFormat::ProblemDetails), "GET", "/own", None).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(res.headers().get(header::CONTENT_TYPE).is_none());
        let bytes = to_bytes(res.into_body(), 1 << 16).await.unwrap();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn an_app_fallback_with_a_body_is_untouched() {
        let routes = Router::new()
            .route("/a", get(|| async { "a" }))
            .fallback(|| async { (StatusCode::NOT_FOUND, "my page") });
        let app = render_errors(tag_framework_fallbacks(routes), ErrorFormat::ProblemDetails);
        let res = send(app, "GET", "/zzz", None).await;
        let bytes = to_bytes(res.into_body(), 1 << 16).await.unwrap();
        assert_eq!(&bytes[..], b"my page");
    }

    #[tokio::test]
    async fn head_is_not_rendered() {
        let res = send(app(ErrorFormat::ProblemDetails), "HEAD", "/nope", None).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_ne!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .map(|v| v.as_bytes()),
            Some(&b"application/problem+json"[..])
        );
    }

    #[tokio::test]
    async fn an_encoded_body_is_not_rendered() {
        let routes = Router::new().route(
            "/e",
            get(|| async {
                let mut r = ApiError::bad_request("x").into_response();
                r.headers_mut()
                    .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                r
            }),
        );
        let app = render_errors(routes, ErrorFormat::ProblemDetails);
        let res = send(app, "GET", "/e", None).await;
        assert_eq!(res.headers()[header::CONTENT_TYPE], "application/json");
    }

    #[tokio::test]
    async fn a_5xx_message_is_opaque_but_details_stay() {
        let mut env = crate::error::test_env::lock();
        env.remove("RUSTANGO_DISCLOSE_ERRORS");
        let routes = Router::new().route(
            "/boom",
            get(|| async {
                ApiError::internal("relation \"users\" missing")
                    .with_details(serde_json::json!({"correlation_id": "abc"}))
            }),
        );
        let app = render_errors(routes, ErrorFormat::Rustango);
        let res = send(app, "GET", "/boom", None).await;
        let v = json(res).await;
        assert_eq!(v["message"], "internal server error");
        assert_eq!(v["details"]["correlation_id"], "abc");
    }

    #[tokio::test]
    async fn vary_and_other_headers_are_kept() {
        let routes = Router::new().route(
            "/limited",
            get(|| async {
                let mut r = ApiError::rate_limited_response("slow down", 7);
                r.headers_mut()
                    .insert(header::VARY, HeaderValue::from_static("Accept"));
                r
            }),
        );
        let app = render_errors(routes, ErrorFormat::ProblemDetails);
        let res = send(app, "GET", "/limited", None).await;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(res.headers()[header::RETRY_AFTER], "7");
        assert_eq!(res.headers()[header::VARY], "Accept");
        assert_eq!(json(res).await["details"]["retry_after"], 7);
    }

    struct Plain;
    impl ErrorRenderer for Plain {
        fn render(&self, err: &ApiError, cx: &ErrorContext<'_>) -> Response {
            format!(
                "{} {} {} {}",
                err.status().as_u16(),
                cx.method(),
                cx.matched_route().unwrap_or("-"),
                cx.accept().unwrap_or("-")
            )
            .into_response()
        }
    }

    #[tokio::test]
    async fn a_custom_renderer_sees_the_context() {
        let res = send(
            app(ErrorFormat::custom(Plain)),
            "DELETE",
            "/posts/1",
            Some("text/x-test"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
        let bytes = to_bytes(res.into_body(), 1 << 16).await.unwrap();
        assert_eq!(&bytes[..], b"405 DELETE /posts/{id} text/x-test");
    }

    #[test]
    fn format_parses_from_settings() {
        assert!(matches!("rustango".parse(), Ok(ErrorFormat::Rustango)));
        assert!(matches!("problem".parse(), Ok(ErrorFormat::ProblemDetails)));
        assert!("json".parse::<ErrorFormat>().is_err());
    }
}
