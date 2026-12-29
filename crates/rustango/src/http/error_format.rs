//! One body format for the errors the framework answers itself: an
//! unknown path, a wrong method, a rejected body, the rate limiter, a
//! panic, the timeout and the body limit.
//!
//! Such responses carry an internal tag. One layer, outermost on the
//! `Cli`, `AppBuilder` and tenancy routers, renders every tagged response
//! in the chosen [`ErrorFormat`](crate::http::error_format::ErrorFormat);
//! on a router of your own, mount it with
//! [`ErrorFormatRouterExt::error_format`](crate::http::error_format::ErrorFormatRouterExt::error_format).
//! An untagged response, such as
//! a handler's own bare `404`, passes through untouched. Pick the format
//! with `Cli::error_format(ErrorFormat::ProblemDetails)` or
//! `[errors] format = "problem"`.

use std::sync::Arc;

use axum::{
    body::HttpBody as _,
    extract::{MatchedPath, Request},
    http::{header, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Json, Router,
};

use super::api_errors::ApiError;
use crate::middleware::after::After;

/// Tag on a response the framework answered: the renderer may replace
/// its body with the app's format.
#[derive(Debug, Clone)]
pub(crate) struct FrameworkError(pub(crate) ApiError);

/// Response mark: a route matched, so a `404` is the handler's own.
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
/// other headers stay the framework's; only the body, its `Content-Type`
/// and `Vary` come from here. A renderer that picks its body from
/// [`ErrorContext::accept`] must set `Vary: Accept`, or a cache may
/// serve one client's format to another. New methods get defaults.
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

struct RustangoRenderer;

impl ErrorRenderer for RustangoRenderer {
    fn render(&self, err: &ApiError, _cx: &ErrorContext<'_>) -> Response {
        Json(err.to_json()).into_response()
    }
}

struct ProblemRenderer;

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

/// Mount the error renderer on a router of your own.
pub trait ErrorFormatRouterExt {
    /// Answer every framework error of this router in `format`: its own
    /// `404` and `405`, rejections, panics, limits. Call it after every
    /// route, nested ones included, and outside the layers that answer
    /// errors.
    #[must_use]
    fn error_format(self, format: ErrorFormat) -> Self;
}

impl ErrorFormatRouterExt for Router {
    fn error_format(self, format: ErrorFormat) -> Self {
        render_errors(tag_framework_fallbacks(self), format)
    }
}

/// Render every tagged response of `router` in `format`.
pub(crate) fn render_errors(router: Router, format: ErrorFormat) -> Router {
    router.layer(RenderErrorsLayer::new(format))
}

/// The renderer as a tower layer, to stack with others under one
/// `Router::layer`: no boxed service or future per request.
#[derive(Clone)]
pub(crate) struct RenderErrorsLayer(ErrorFormat);

impl RenderErrorsLayer {
    pub(crate) fn new(format: ErrorFormat) -> Self {
        Self(format)
    }
}

impl<S> tower::Layer<S> for RenderErrorsLayer {
    type Service = RenderErrors<S>;
    fn layer(&self, inner: S) -> Self::Service {
        RenderErrors {
            inner,
            format: self.0.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RenderErrors<S> {
    inner: S,
    format: ErrorFormat,
}

/// The request side a render needs, kept until the response.
pub(crate) struct Seen {
    format: ErrorFormat,
    method: Method,
    request_id: Option<String>,
    /// `None` for the default format, which reads neither.
    asked: Option<Asked>,
}

struct Asked {
    uri: axum::http::Uri,
    accept: Option<HeaderValue>,
}

impl<S> tower::Service<Request> for RenderErrors<S>
where
    S: tower::Service<Request, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = After<S::Future, Seen, Response>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        // A HEAD answer has no body to render.
        if req.method() == Method::HEAD {
            return After::passthrough(self.inner.call(req));
        }
        let seen = Seen {
            format: self.format.clone(),
            method: req.method().clone(),
            request_id: request_id_of(&req),
            asked: (!matches!(self.format, ErrorFormat::Rustango)).then(|| Asked {
                uri: req.uri().clone(),
                accept: req.headers().get(header::ACCEPT).cloned(),
            }),
        };
        After::new(self.inner.call(req), seen, render_step)
    }
}

#[allow(clippy::needless_pass_by_value)] // the `After` step owns its state
fn render_step(seen: Seen, res: &mut Response) {
    // An encoded body was rewritten by a layer inside; leave it.
    if res.extensions().get::<FrameworkError>().is_none()
        || res.headers().contains_key(header::CONTENT_ENCODING)
    {
        return;
    }
    *res = render(&seen, std::mem::take(res));
}

fn render(seen: &Seen, res: Response) -> Response {
    let (mut parts, _) = res.into_parts();
    let Some(FrameworkError(err)) = parts.extensions.remove::<FrameworkError>() else {
        unreachable!("checked by the caller")
    };
    let err = err.for_client();
    let routed = parts.extensions.remove::<Routed>();
    let asked = seen.asked.as_ref();
    let cx = ErrorContext {
        method: &seen.method,
        path: asked.map_or("", |a| a.uri.path()),
        matched_route: routed
            .as_ref()
            .and_then(|r| r.0.as_ref())
            .map(MatchedPath::as_str),
        request_id: seen.request_id.as_deref(),
        accept: asked
            .and_then(|a| a.accept.as_ref())
            .and_then(|v| v.to_str().ok()),
    };
    tracing::debug!(
        target: "rustango::http::errors",
        status = err.status().as_u16(),
        code = err.code(),
        method = %seen.method,
        route = cx.matched_route.unwrap_or("-"),
        request_id = cx.request_id.unwrap_or("-"),
        "framework error"
    );
    let renderer = seen.format.renderer();
    let (rendered, body) = renderer.render(&err, &cx).into_parts();
    super::error_pages::strip_body_headers(&mut parts.headers);
    // Only what the trait promises: the status and other headers stay ours.
    let content_type = rendered
        .headers
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static(renderer.content_type()));
    parts.headers.insert(header::CONTENT_TYPE, content_type);
    for vary in rendered.headers.get_all(header::VARY) {
        parts.headers.append(header::VARY, vary.clone());
    }
    Response::from_parts(parts, body)
}

#[cfg(feature = "_http_layers")]
fn request_id_of(req: &Request) -> Option<String> {
    req.extensions()
        .get::<crate::middleware::request_id::RequestId>()
        .map(|id| id.0.clone())
        .filter(|id| !id.is_empty())
}

#[cfg(not(feature = "_http_layers"))]
fn request_id_of(_req: &Request) -> Option<String> {
    None
}

/// Tag `router`'s own 404 and 405: axum's default fallback, and a wrong
/// method on a route (its `Allow` header kept). Call it after every route
/// and fallback is added. A fallback the app set is left alone.
pub(crate) fn tag_framework_fallbacks(router: Router) -> Router {
    match mark_framework_fallbacks(router) {
        (router, Some(unmatched)) => router.layer(unmatched),
        (router, None) => router,
    }
}

/// [`tag_framework_fallbacks`], leaving the `404` tag layer to the caller
/// so it can share one `Router::layer` with its neighbours.
pub(crate) fn mark_framework_fallbacks(router: Router) -> (Router, Option<TagUnmatchedLayer>) {
    let default_fallback = has_default_fallback(&router);
    let router = router.method_not_allowed_fallback(method_not_allowed);
    // axum refuses a route layer on a router without routes.
    let router = if router.has_routes() {
        router.route_layer(MarkRoutedLayer)
    } else {
        router
    };
    (router, default_fallback.then_some(TagUnmatchedLayer))
}

/// Whether `router` still has axum's own fallback. axum shows this only
/// in `Debug`; a test pins it.
// axum 0.8.9: `Router`'s `Debug` prints its `default_fallback` field.
fn has_default_fallback(router: &Router) -> bool {
    !format!("{router:?}").contains("default_fallback: false")
}

async fn method_not_allowed() -> Response {
    tagged(
        StatusCode::METHOD_NOT_ALLOWED.into_response(),
        ApiError::fixed(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
    )
}

/// Route layer: marks an error response of a matched route as the handler's own.
#[derive(Clone, Copy)]
struct MarkRoutedLayer;

impl<S> tower::Layer<S> for MarkRoutedLayer {
    type Service = MarkRouted<S>;
    fn layer(&self, inner: S) -> Self::Service {
        MarkRouted { inner }
    }
}

#[derive(Clone)]
struct MarkRouted<S> {
    inner: S,
}

impl<S> tower::Service<Request> for MarkRouted<S>
where
    S: tower::Service<Request, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = After<S::Future, Option<MatchedPath>, Response>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        let matched = req.extensions().get::<MatchedPath>().cloned();
        After::new(self.inner.call(req), matched, mark_routed)
    }
}

/// Only an error status is ever read for the mark (a 404, or a tagged
/// error), so a success skips the extension map's allocation.
fn mark_routed(matched: Option<MatchedPath>, res: &mut Response) {
    if res.status().is_client_error() || res.status().is_server_error() {
        res.extensions_mut().insert(Routed(matched));
    }
}

/// Tags axum's default-fallback `404`; no boxed future per request.
#[derive(Clone, Copy)]
pub(crate) struct TagUnmatchedLayer;

impl<S> tower::Layer<S> for TagUnmatchedLayer {
    type Service = TagUnmatched<S>;
    fn layer(&self, inner: S) -> Self::Service {
        TagUnmatched { inner }
    }
}

#[derive(Clone)]
pub(crate) struct TagUnmatched<S> {
    inner: S,
}

impl<S> tower::Service<Request> for TagUnmatched<S>
where
    S: tower::Service<Request, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = After<S::Future, (), Response>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        After::new(self.inner.call(req), (), tag_unmatched)
    }
}

#[allow(clippy::needless_pass_by_value)] // the `After` step owns its state
fn tag_unmatched((): (), res: &mut Response) {
    let unmatched_empty = res.status() == StatusCode::NOT_FOUND
        && res.extensions().get::<Routed>().is_none()
        && res.extensions().get::<FrameworkError>().is_none()
        && !res.headers().contains_key(header::CONTENT_TYPE)
        && res.body().size_hint().exact() == Some(0);
    if unmatched_empty {
        res.extensions_mut().insert(FrameworkError(ApiError::fixed(
            StatusCode::NOT_FOUND,
            "not found",
        )));
    }
}

/// The framework's `404` for a path nothing serves: empty until rendered.
#[cfg(any(feature = "tenancy", all(feature = "_dynmodels", feature = "admin")))]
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

#[cfg(test)]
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

    /// The renderer sets only the body, `Content-Type` and `Vary`.
    struct Noisy;
    impl ErrorRenderer for Noisy {
        fn render(&self, _err: &ApiError, _cx: &ErrorContext<'_>) -> Response {
            let mut r = (StatusCode::IM_A_TEAPOT, "noisy").into_response();
            let h = r.headers_mut();
            h.insert(header::VARY, HeaderValue::from_static("Accept"));
            h.insert(header::SET_COOKIE, HeaderValue::from_static("x=1"));
            h.insert(header::RETRY_AFTER, HeaderValue::from_static("999"));
            r
        }
    }

    #[tokio::test]
    async fn a_renderer_sets_only_content_type_and_vary() {
        let routes = Router::new().route(
            "/limited",
            get(|| async {
                let mut r = ApiError::rate_limited_response("slow down", 7);
                r.headers_mut()
                    .insert(header::VARY, HeaderValue::from_static("Origin"));
                r
            }),
        );
        let res = send(
            routes.error_format(ErrorFormat::custom(Noisy)),
            "GET",
            "/limited",
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(res.headers()[header::RETRY_AFTER], "7");
        assert!(res.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        let vary: Vec<_> = res.headers().get_all(header::VARY).iter().collect();
        assert_eq!(vary, ["Origin", "Accept"]);
    }

    /// An app fallback is the app's answer, a bare `404` too.
    #[tokio::test]
    async fn an_app_fallback_passes_through() {
        let routes = Router::new()
            .route("/a", get(|| async { "a" }))
            .fallback(|| async { StatusCode::NOT_FOUND });
        let res = send(
            routes.error_format(ErrorFormat::ProblemDetails),
            "GET",
            "/zzz",
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(res.headers().get(header::CONTENT_TYPE).is_none());
        assert!(to_bytes(res.into_body(), 1 << 16).await.unwrap().is_empty());
    }

    /// axum shows its default fallback only in `Debug`; this pins it.
    #[test]
    fn the_default_fallback_is_seen() {
        let r = Router::new().route("/a", get(|| async { "a" }));
        assert!(has_default_fallback(&r));
        assert!(!has_default_fallback(&r.clone().fallback(|| async { "x" })));
        assert!(!has_default_fallback(&r.fallback_service(
            Router::new().route("/b", get(|| async { "b" }))
        )));
    }

    /// A NUL byte in a path segment is a `400` in the app's format.
    #[cfg(any(feature = "admin", feature = "template_views"))]
    #[tokio::test]
    async fn the_public_extractors_answer_in_the_format() {
        let routes = Router::new().route(
            "/p/{id}",
            get(|crate::http::Path(id): crate::http::Path<i64>| async move { id.to_string() }),
        );
        let app = routes.error_format(ErrorFormat::ProblemDetails);
        for uri in ["/p/x", "/p/a%00b"] {
            let res = send(app.clone(), "GET", uri, None).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(
                res.headers()[header::CONTENT_TYPE],
                "application/problem+json",
                "{uri}"
            );
        }
    }

    /// A framework constant 5xx message is kept; an app's is not.
    #[tokio::test]
    async fn a_framework_5xx_message_is_kept() {
        let mut env = crate::error::test_env::lock();
        env.remove("RUSTANGO_DISCLOSE_ERRORS");
        let routes = Router::new()
            .route(
                "/down",
                get(|| async {
                    ApiError::fixed(StatusCode::SERVICE_UNAVAILABLE, "under maintenance")
                }),
            )
            .route(
                "/app",
                get(|| async { ApiError::service_unavailable("db at 10.0.0.5 down") }),
            );
        let app = routes.error_format(ErrorFormat::Rustango);
        let v = json(send(app.clone(), "GET", "/down", None).await).await;
        assert_eq!(v["message"], "under maintenance");
        let v = json(send(app, "GET", "/app", None).await).await;
        assert_eq!(v["message"], "service unavailable");
    }

    #[test]
    fn format_parses_from_settings() {
        assert!(matches!("rustango".parse(), Ok(ErrorFormat::Rustango)));
        assert!(matches!("problem".parse(), Ok(ErrorFormat::ProblemDetails)));
        assert!("json".parse::<ErrorFormat>().is_err());
    }
}
