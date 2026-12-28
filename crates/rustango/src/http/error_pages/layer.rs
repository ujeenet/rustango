//! The error-pages layer itself; see [`super`] for the rules.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{ready, Context as TaskContext, Poll};

use axum::body::{Body, HttpBody as _};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use tera::{Context, Tera};

use super::{accept_mentions, accepts_html, error_words, KeepBody, Message, MAX_MESSAGE_BYTES};

/// Whose errors the layer dresses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scope {
    /// Browsers and htmx, an unmarked HTML body too; an empty body for any
    /// other client gets the [`Message`] as text.
    Everyone,
    /// Page loads in a browser; every other response stays as it is.
    Navigation,
}

/// Configuration of the error-pages layer. Mount it with
/// [`ErrorPagesRouterExt::error_pages`], or hand it to
/// `server::Builder::error_pages` / `AppBuilder::error_pages`.
#[derive(Clone)]
pub struct ErrorPagesLayer {
    scope: Scope,
    templates: Option<Arc<Tera>>,
    htmx_target: Option<String>,
    htmx_swap: String,
    brand_name: Option<String>,
    brand_logo_url: Option<String>,
    brand_css: Option<String>,
    theme_mode: &'static str,
    /// Tenant context for resolving the signed-in user, when the layer
    /// sits outside the router that mounts it.
    #[cfg(feature = "tenancy")]
    pub(crate) user_context: axum::http::Extensions,
}

impl Default for ErrorPagesLayer {
    fn default() -> Self {
        Self {
            scope: Scope::Everyone,
            templates: None,
            htmx_target: Some("#flash".to_owned()),
            htmx_swap: "innerHTML show:window:top".to_owned(),
            brand_name: None,
            brand_logo_url: None,
            brand_css: None,
            theme_mode: "auto",
            #[cfg(feature = "tenancy")]
            user_context: axum::http::Extensions::new(),
        }
    }
}

impl std::fmt::Debug for ErrorPagesLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErrorPagesLayer")
            .field("scope", &self.scope)
            .field("templates", &self.templates.is_some())
            .field("htmx_target", &self.htmx_target)
            .field("htmx_swap", &self.htmx_swap)
            .field("brand_name", &self.brand_name)
            .finish_non_exhaustive()
    }
}

impl ErrorPagesLayer {
    /// Built-in pages only; htmx errors retargeted to `#flash`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Only for a page load in a browser. htmx, `fetch` and API clients get
    /// the response unchanged, and so does an app's own HTML error body.
    /// The servers mount this one when nothing else is set.
    #[must_use]
    pub fn navigation_only(mut self) -> Self {
        self.scope = Scope::Navigation;
        self
    }

    /// `[errors]` and `[brand]` from settings. `[errors] enabled` unset is
    /// [`Self::navigation_only`], `true` dresses htmx errors too, and
    /// `false` is `None`. Templates that do not load are logged and the
    /// built-in pages are used.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn from_settings(settings: &crate::config::Settings) -> Option<Self> {
        let errors = &settings.errors;
        let mut layer = match errors.enabled {
            Some(false) => return None,
            Some(true) => Self::new(),
            None => Self::new().navigation_only(),
        }
        .brand(&settings.brand);
        if let Some(target) = &errors.htmx_target {
            layer = layer.htmx_target((!target.is_empty()).then_some(target.as_str()));
        }
        let dir = errors.templates.as_deref().unwrap_or("templates");
        let glob = format!("{}/**/*.html", dir.trim_end_matches('/'));
        if std::path::Path::new(dir).join("errors").is_dir() {
            match crate::templates::extensions::html_tera_from_glob(&glob) {
                Ok(tera) => layer = layer.templates(Arc::new(tera)),
                Err(e) => tracing::warn!(
                    target: "rustango::errors",
                    glob = %glob,
                    error = ?e,
                    "error-page templates did not load; using the built-in pages"
                ),
            }
        }
        Some(layer)
    }

    /// The app's templates, searched for the `errors/*.html` overrides.
    #[must_use]
    pub fn templates(mut self, tera: Arc<Tera>) -> Self {
        self.templates = Some(tera);
        self
    }

    /// CSS selector for `HX-Retarget` (default `#flash`); `None` sends no
    /// `HX-Retarget` / `HX-Reswap`.
    #[must_use]
    pub fn htmx_target(mut self, selector: Option<&str>) -> Self {
        self.htmx_target = selector.map(str::to_owned);
        self
    }

    /// `HX-Reswap` value (default `innerHTML show:window:top`).
    #[must_use]
    pub fn htmx_swap(mut self, swap: impl Into<String>) -> Self {
        self.htmx_swap = swap.into();
        self
    }

    /// Name, logo URL, accent colour and theme of the built-in page, from
    /// `[brand]`. The theme needs `tenancy`, whose brand code it reuses.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn brand(mut self, brand: &crate::config::BrandSettings) -> Self {
        self.brand_name = brand.name.clone().filter(|n| !n.is_empty());
        self.brand_logo_url = brand.logo_url.clone().filter(|u| !u.is_empty());
        self.brand_css = crate::styles::brand_css(brand.primary_color.as_deref());
        #[cfg(feature = "tenancy")]
        {
            if let Some(mode) = brand
                .theme_mode
                .as_deref()
                .and_then(crate::tenancy::branding::validate_theme_mode)
            {
                self.theme_mode = mode;
            }
        }
        self
    }

    /// The first of the app's `errors/*.html` for this answer.
    fn app_template(&self, asker: Asker, status: StatusCode) -> Option<(&Tera, &str)> {
        let tera = self.templates.as_deref()?;
        let code = status.as_u16();
        let names = match asker {
            Asker::Browser => vec![
                format!("errors/{code}.html"),
                format!("errors/{}xx.html", code / 100),
                "errors/default.html".to_owned(),
            ],
            Asker::Htmx => vec!["errors/partial.html".to_owned()],
            Asker::Other => return None,
        };
        let name = names
            .iter()
            .find_map(|n| tera.get_template_names().find(|t| *t == n.as_str()))?;
        Some((tera, name))
    }

    /// Whether any page of the app can show; the built-in ones read neither
    /// the user nor the cookies.
    fn has_app_templates(&self) -> bool {
        self.templates
            .as_ref()
            .is_some_and(|t| t.get_template_names().any(|n| n.starts_with("errors/")))
    }

    /// Who asked, as far as this layer cares.
    fn asker(&self, req: &Request<Body>) -> Asker {
        // A HEAD answer has no body to dress.
        if req.method() == Method::HEAD {
            return Asker::Other;
        }
        match self.scope {
            Scope::Navigation if is_page_load(req.headers()) => Asker::Browser,
            Scope::Navigation => Asker::Other,
            Scope::Everyone if req.headers().contains_key("hx-request") => Asker::Htmx,
            Scope::Everyone if accepts_html(req.headers()) => Asker::Browser,
            Scope::Everyone => Asker::Other,
        }
    }
}

/// Whether a browser loads this as a page: a link, the address bar, a form
/// or a frame. Browsers say so in `Sec-Fetch-*`; without them (plain HTTP,
/// old browsers) `Accept` has to do.
fn is_page_load(headers: &HeaderMap) -> bool {
    let is = |name: &str, wanted: &[&str]| {
        headers.get(name).is_none_or(|v| {
            v.to_str()
                .is_ok_and(|v| wanted.iter().any(|w| v.eq_ignore_ascii_case(w)))
        })
    };
    accepts_html(headers)
        && !accept_mentions(headers, "json")
        && !headers.contains_key("hx-request")
        && !headers.contains_key("x-requested-with")
        && is("sec-fetch-mode", &["navigate"])
        && is("sec-fetch-dest", &["document", "iframe", "frame"])
}

/// Adds `.error_pages(layer)` to a router.
pub trait ErrorPagesRouterExt {
    #[must_use]
    fn error_pages(self, layer: ErrorPagesLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> ErrorPagesRouterExt for Router<S> {
    fn error_pages(self, layer: ErrorPagesLayer) -> Self {
        self.layer(PagesStep::from(layer))
    }
}

/// The tower layer behind [`ErrorPagesRouterExt::error_pages`], to stack
/// with others under one `Router::layer`. It boxes a future only for an
/// error it dresses.
#[derive(Clone)]
pub(crate) struct PagesStep {
    cfg: Arc<ErrorPagesLayer>,
    keeps_request: bool,
}

impl From<ErrorPagesLayer> for PagesStep {
    fn from(layer: ErrorPagesLayer) -> Self {
        Self {
            keeps_request: layer.has_app_templates(),
            cfg: Arc::new(layer),
        }
    }
}

impl<S> tower::Layer<S> for PagesStep {
    type Service = Pages<S>;
    fn layer(&self, inner: S) -> Self::Service {
        Pages {
            inner,
            step: self.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Pages<S> {
    inner: S,
    step: PagesStep,
}

impl<S> tower::Service<Request<Body>> for Pages<S>
where
    S: tower::Service<Request<Body>, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Dressing<S::Future>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let PagesStep { cfg, keeps_request } = &self.step;
        let asker = cfg.asker(&req);
        // `Everyone` marks other clients' errors with `Vary` too.
        let dresses =
            req.method() != Method::HEAD && (asker != Asker::Other || cfg.scope == Scope::Everyone);
        let seen = dresses.then(|| Seen {
            cfg: cfg.clone(),
            asker,
            uri: req.uri().clone(),
            #[cfg(feature = "admin")]
            nonce: req.extensions().get().cloned(),
            locale: req.extensions().get().cloned(),
            kept: (*keeps_request && asker != Asker::Other).then(|| Kept::of(&req, asker)),
        });
        Dressing {
            inner: self.inner.call(req),
            seen,
            page: None,
        }
    }
}

pin_project_lite::pin_project! {
    /// The inner response, then the page when it is an error to dress.
    pub(crate) struct Dressing<F> {
        #[pin]
        inner: F,
        seen: Option<Seen>,
        page: Option<Pin<Box<dyn Future<Output = Response> + Send>>>,
    }
}

impl<F, E> Future for Dressing<F>
where
    F: Future<Output = Result<Response, E>>,
{
    type Output = Result<Response, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if this.page.is_none() {
            let res = ready!(this.inner.poll(cx))?;
            let status = res.status();
            let error = status.is_client_error() || status.is_server_error();
            match this.seen.take() {
                Some(seen) if error => *this.page = Some(Box::pin(dress(seen, res))),
                _ => return Poll::Ready(Ok(res)),
            }
        }
        let page = this.page.as_mut().expect("set above");
        page.as_mut().poll(cx).map(Ok)
    }
}

/// What the page needs of the request, read before the handler runs.
struct Seen {
    cfg: Arc<ErrorPagesLayer>,
    asker: Asker,
    uri: axum::http::Uri,
    #[cfg(feature = "admin")]
    nonce: Option<crate::middleware::csp_nonce::Nonce>,
    /// From a `LocaleMiddleware` outside this layer.
    locale: Option<crate::i18n::middleware::ActiveLocale>,
    /// Only when the app has pages of its own.
    kept: Option<Kept>,
}

impl Seen {
    fn nonce(&self) -> &str {
        #[cfg(feature = "admin")]
        let nonce = self.nonce.as_ref().map_or("", |n| n.value());
        #[cfg(not(feature = "admin"))]
        let nonce = "";
        nonce
    }
}

/// Who asked, read before the handler runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asker {
    Browser,
    Htmx,
    Other,
}

/// What an app's page needs from the request: cookies and a few `Arc`s,
/// never the whole extension map. Kept only for HTML and htmx requests.
/// `csrf` is the fallback when no CSRF layer runs inside.
struct Kept {
    /// The `Cookie` headers; every header and `uri` only when the page
    /// must resolve the tenant again, since a resolver may read any.
    headers: HeaderMap,
    csrf: crate::forms::csrf::CsrfCookieSpec,
    #[cfg(feature = "tenancy")]
    uri: Option<axum::http::Uri>,
    #[cfg(feature = "tenancy")]
    tenant: axum::http::Extensions,
}

impl Kept {
    fn of(req: &Request<Body>, asker: Asker) -> Self {
        #[cfg(feature = "tenancy")]
        let tenant = {
            use crate::core::tenant::DispatchedOrg;
            let mut tenant = axum::http::Extensions::new();
            if asker == Asker::Browser {
                crate::tenancy::extractors::MountedTenantContext::copy_all(
                    req.extensions(),
                    &mut tenant,
                );
                // The dispatched org spares the page a second resolve.
                if let Some(org) = req.extensions().get::<DispatchedOrg>() {
                    if !tenant.is_empty() {
                        tenant.insert(org.clone());
                    }
                }
            }
            tenant
        };
        #[cfg(feature = "tenancy")]
        let resolves =
            asker == Asker::Browser && tenant.get::<crate::core::tenant::DispatchedOrg>().is_none();
        #[cfg(not(feature = "tenancy"))]
        let resolves = {
            let _ = asker;
            false
        };
        Self {
            headers: if resolves {
                req.headers().clone()
            } else {
                cookies_of(req.headers())
            },
            csrf: crate::forms::csrf::CsrfCookieSpec::active(req.extensions()),
            #[cfg(feature = "tenancy")]
            uri: resolves.then(|| req.uri().clone()),
            #[cfg(feature = "tenancy")]
            tenant,
        }
    }
}

/// Only the `Cookie` headers of `headers`: what the CSRF stamp and the
/// session read.
fn cookies_of(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for v in headers.get_all(header::COOKIE) {
        out.append(header::COOKIE, v.clone());
    }
    out
}

/// `res`, a 4xx or 5xx, as `seen` should get it.
async fn dress(seen: Seen, mut res: Response) -> Response {
    let status = res.status();
    let cfg = &*seen.cfg;
    let navigation = cfg.scope == Scope::Navigation;
    // Who asked picks the body, so caches must key on it, passthroughs too.
    // A navigation's page is never cached and its passthroughs are untouched.
    if !navigation {
        add_vary(res.headers_mut());
    }
    if res.extensions().get::<KeepBody>().is_some() {
        return res;
    }
    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let plain = content_type.starts_with("text/plain");
    let html = content_type.starts_with("text/html");
    let text = content_type.is_empty() || plain || html;
    let has_message = res.extensions().get::<Message>().is_some();
    let disclose = crate::error::body::disclose_server_errors();
    let shows_message = status.is_client_error() || disclose;

    if seen.asker == Asker::Other {
        // Other clients keep the body; an empty one gets the message.
        if !(text && has_message && shows_message && res.body().size_hint().exact() == Some(0)) {
            return res;
        }
        let (mut parts, _) = res.into_parts();
        let Some(Message(message)) = parts.extensions.remove::<Message>() else {
            unreachable!("checked above")
        };
        set_body_headers(&mut parts.headers, "text/plain; charset=utf-8");
        return Response::from_parts(parts, Body::from(message));
    }
    if navigation && !replaceable(&res, plain, html) {
        return res;
    }
    // A browser gets a page for JSON only when the handler gave words for it.
    if !(text || (content_type.contains("json") && has_message)) {
        return res;
    }

    let (mut parts, body) = res.into_parts();
    // The page wins over the error format, but keeps the id to find in the log.
    let tag = parts
        .extensions
        .remove::<crate::http::error_format::FrameworkError>();
    let error_id = tag
        .as_ref()
        .and_then(|t| t.0.details()?.get("correlation_id")?.as_str())
        .unwrap_or("");
    let (title, default_message) = error_words(status);
    let message = match parts.extensions.remove::<Message>() {
        Some(Message(m)) if shows_message => m,
        // axum's rejections and the CSRF check say what was wrong in plain text.
        None if plain && shows_message && !parts.headers.contains_key(header::CONTENT_ENCODING) => {
            axum::body::to_bytes(body, MAX_MESSAGE_BYTES)
                .await
                .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
                .unwrap_or_default()
        }
        _ => String::new(),
    };
    let message = if message.is_empty() {
        default_message.to_owned()
    } else {
        capitalize(&message)
    };

    let mut ctx = Context::new();
    ctx.insert("code", &status.as_u16());
    ctx.insert("title", title);
    ctx.insert("message", &message);
    ctx.insert("path", seen.uri.path());
    ctx.insert("error_id", error_id);
    ctx.insert("csp_nonce", seen.nonce());
    ctx.insert("brand_name", &cfg.brand_name);
    ctx.insert("brand_logo_url", &cfg.brand_logo_url);
    ctx.insert("brand_css", &cfg.brand_css);
    for (k, v) in crate::styles::inline_vars() {
        ctx.insert(k, &v);
    }
    ctx.insert("theme_mode", cfg.theme_mode);
    // A `LocaleMiddleware` inside this layer tells it on the response.
    if let Some(locale) = parts.extensions.get().or(seen.locale.as_ref()) {
        let crate::i18n::middleware::ActiveLocale(code) = locale;
        crate::i18n::tera_tags::insert_language(&mut ctx, code);
    }
    if seen.asker == Asker::Htmx {
        if let Some(target) = cfg
            .htmx_target
            .as_deref()
            .and_then(|t| HeaderValue::from_str(t).ok())
        {
            parts.headers.insert("hx-retarget", target);
            if let Ok(swap) = HeaderValue::from_str(&cfg.htmx_swap) {
                parts.headers.insert("hx-reswap", swap);
            }
        }
    }
    let own = match (cfg.app_template(seen.asker, status), &seen.kept) {
        (Some((tera, name)), Some(kept)) => {
            if seen.asker == Asker::Browser {
                insert_user(cfg, kept, &mut ctx).await;
            } else {
                insert_no_user(&mut ctx);
            }
            render_own(tera, name, kept, &parts, &mut ctx)
        }
        _ => None,
    };
    let (html, set_cookie) = match own {
        Some((html, set_cookie)) => (Some(html), set_cookie),
        None => (render_builtin(seen.asker, &ctx), None),
    };
    if let Some(c) = set_cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
        parts.headers.append(header::SET_COOKIE, c);
    }
    let (content_type, body) = match html {
        Some(html) => ("text/html; charset=utf-8", html),
        None => ("text/plain; charset=utf-8", message),
    };
    set_body_headers(&mut parts.headers, content_type);
    // The page may name the user and carry a CSRF token.
    crate::http::vary::mark_no_store(&mut parts.headers);
    crate::http::vary::add_vary(&mut parts.headers, "Cookie");
    Response::from_parts(parts, Body::from(body))
}

/// Whether a page may take the place of this body when the app did not ask
/// for pages: never of its own HTML, an encoded body, or text too long to
/// be a message.
fn replaceable(res: &Response, plain: bool, html: bool) -> bool {
    let size = res.body().size_hint().upper();
    let small = |max: usize| size.is_some_and(|n| n <= max as u64);
    if html || res.headers().contains_key(header::CONTENT_ENCODING) {
        return false;
    }
    match res.headers().contains_key(header::CONTENT_TYPE) {
        false => small(0),
        true if plain => small(MAX_MESSAGE_BYTES),
        true => true,
    }
}

/// The old body's length, encoding, validators and range go with it.
fn set_body_headers(headers: &mut HeaderMap, content_type: &'static str) {
    super::strip_body_headers(headers);
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
}

/// Add `Accept` and `HX-Request` to `Vary`, keeping the tokens already there.
fn add_vary(headers: &mut HeaderMap) {
    let present: Vec<String> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .collect();
    if present.iter().any(|t| t == "*") {
        return;
    }
    for name in ["Accept", "HX-Request"] {
        if !present.iter().any(|t| t.eq_ignore_ascii_case(name)) {
            headers.append(header::VARY, HeaderValue::from_static(name));
        }
    }
}

fn insert_no_user(ctx: &mut Context) {
    ctx.insert("user", &None::<()>);
    ctx.insert("username", &None::<String>);
    ctx.insert("is_superuser", &false);
}

#[cfg(feature = "tenancy")]
async fn insert_user(cfg: &ErrorPagesLayer, kept: &Kept, ctx: &mut Context) {
    use axum::extract::FromRequestParts as _;
    let mut req = Request::new(());
    *req.headers_mut() = kept.headers.clone();
    if let Some(uri) = &kept.uri {
        *req.uri_mut() = uri.clone();
    }
    *req.extensions_mut() = kept.tenant.clone();
    if req.extensions().is_empty() {
        req.extensions_mut().extend(cfg.user_context.clone());
    }
    let (mut parts, ()) = req.into_parts();
    let Ok(crate::tenancy::extractors::SessionUser(Some(user))) =
        crate::tenancy::extractors::SessionUser::from_request_parts(&mut parts, &()).await
    else {
        return insert_no_user(ctx);
    };
    ctx.insert(
        "user",
        &serde_json::json!({ "username": user.username, "is_superuser": user.is_superuser }),
    );
    ctx.insert("username", &user.username);
    ctx.insert("is_superuser", &user.is_superuser);
}

#[cfg(not(feature = "tenancy"))]
async fn insert_user(_cfg: &ErrorPagesLayer, _kept: &Kept, ctx: &mut Context) {
    insert_no_user(ctx);
}

/// The app's template `name`, and the CSRF `Set-Cookie` it needs: only a
/// template that names `csrf_token` / `csrf_input` sets one. `None` when it
/// fails to render, for the built-in page to take over.
fn render_own(
    tera: &Tera,
    name: &str,
    kept: &Kept,
    parts: &axum::http::response::Parts,
    ctx: &mut Context,
) -> Option<(String, Option<String>)> {
    // Tera 2's `safe` renders an undefined value as empty, so ask
    // the template what it reads instead of retrying on an error.
    let needs_csrf = tera
        .get_template_variables(name)
        .is_ok_and(|v| v.contains("csrf_token") || v.contains("csrf_input"));
    let mut set_cookie = None;
    if needs_csrf {
        // The CSRF layer this response came through names the cookie; it ran
        // after `Kept::of`, so the request could not say.
        let csrf = crate::forms::csrf::CsrfCookieSpec::on_response(&parts.extensions)
            .unwrap_or_else(|| kept.csrf.clone());
        set_cookie =
            crate::forms::csrf::stamp_onto_response(&kept.headers, &parts.headers, &csrf, ctx);
    }
    match tera.render(name, ctx) {
        Ok(html) => Some((html, set_cookie)),
        Err(e) => {
            tracing::error!(
                target: "rustango::errors",
                template = %name,
                error = ?e,
                "error page failed to render; using the built-in page"
            );
            None
        }
    }
}

/// The built-in page or fragment; `None` only when it fails to render.
fn render_builtin(asker: Asker, ctx: &Context) -> Option<String> {
    let name = if asker == Asker::Htmx {
        "partial.html"
    } else {
        "error.html"
    };
    builtin_tera()
        .render(name, ctx)
        .map_err(|e| {
            tracing::error!(target: "rustango::errors", error = ?e, "built-in error page failed to render");
        })
        .ok()
}

/// The built-in error page templates, by name.
pub(crate) const BUILTIN_TEMPLATES: &[(&str, &str)] = &[
    crate::styles::THEME_HEAD,
    crate::styles::THEME_TOKENS,
    ("error.html", include_str!("error.html")),
    ("partial.html", include_str!("partial.html")),
];

pub(crate) fn builtin_tera() -> &'static Tera {
    static TERA: OnceLock<Tera> = OnceLock::new();
    TERA.get_or_init(|| {
        crate::templates::extensions::builtin_html_tera(BUILTIN_TEMPLATES.iter().copied())
            .expect("built-in error pages parse")
    })
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse as _;
    use axum::routing::get;
    use serde_json::json;
    use tower::ServiceExt as _;

    use super::*;
    use crate::http::error_pages::{not_found, PageError};

    fn kept(asker: Asker, f: impl FnOnce(&mut Request<Body>)) -> Kept {
        let mut req = Request::builder()
            .uri("/page")
            .header(header::HOST, "acme.test")
            .header(header::COOKIE, "a=1")
            .header(header::COOKIE, "b=2")
            .header("x-org", "acme")
            .body(Body::empty())
            .unwrap();
        f(&mut req);
        Kept::of(&req, asker)
    }

    /// The page keeps only the cookies of every HTML request; all headers
    /// only when it has to resolve the tenant from them.
    #[tokio::test]
    async fn kept_copies_only_what_the_page_reads() {
        let cookies = |k: &Kept| {
            let all: Vec<_> = k.headers.get_all(header::COOKIE).iter().collect();
            (all.len(), k.headers.len())
        };
        assert_eq!(cookies(&kept(Asker::Htmx, |_| {})), (2, 2));
        let browser = kept(Asker::Browser, |_| {});
        #[cfg(feature = "tenancy")]
        {
            // No mounted context: the layer's own context resolves from headers.
            assert_eq!(cookies(&browser), (2, 4));
            assert!(browser.uri.is_some());
        }
        #[cfg(not(feature = "tenancy"))]
        assert_eq!(cookies(&browser), (2, 2));
        #[cfg(all(feature = "tenancy", feature = "sqlite"))]
        {
            use crate::core::tenant::DispatchedOrg;
            use crate::sql::sqlx;
            use crate::tenancy::extractors::TenantContext;
            use crate::tenancy::{session::SessionSecret, ChainResolver, TenantPools};
            let secret = || SessionSecret::from_bytes(vec![7; 32]);
            let ctx = Arc::new(TenantContext::<sqlx::Sqlite> {
                pools: Arc::new(TenantPools::new(
                    crate::sql::SqlitePool::connect_lazy("sqlite::memory:").unwrap(),
                )),
                resolver: ChainResolver::new(),
                session_secret: secret(),
                operator_secret: secret(),
            });
            let org = Arc::new(crate::testkit::org_with(|o| o.slug = "acme".into()));
            // A dispatched org is reused, so the page needs only the cookies.
            let dispatched = kept(Asker::Browser, |r| {
                r.extensions_mut().insert(ctx);
                r.extensions_mut().insert(DispatchedOrg(org));
            });
            assert_eq!(cookies(&dispatched), (2, 2));
            assert!(dispatched.uri.is_none());
        }
    }

    fn tera(templates: &[(&str, &str)]) -> Arc<Tera> {
        let mut tera = crate::templates::extensions::html_tera();
        tera.add_raw_templates(templates.iter().copied()).unwrap();
        Arc::new(tera)
    }

    fn app(layer: ErrorPagesLayer) -> Router {
        let r = Router::new()
            .route(
                "/forbidden",
                get(|| async { PageError::forbidden("ask Bob") }),
            )
            .route(
                "/broken",
                get(|| async { PageError::server("db: password=hunter2") }),
            )
            .route(
                "/json",
                get(|| async { (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "x"}))) }),
            )
            .route(
                "/kept",
                get(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        KeepBody,
                        axum::response::Html("<p>mine</p>"),
                    )
                }),
            )
            .route(
                "/body",
                axum::routing::post(|axum::Json(v): axum::Json<serde_json::Value>| async move {
                    v.to_string()
                }),
            )
            .route(
                "/xss",
                get(|| async { PageError::not_found("<script>alert(1)</script>") }),
            )
            .fallback(not_found);
        #[cfg(feature = "admin")]
        let r = r.route(
            "/admin-denied",
            get(|| async {
                crate::admin::AdminError::Forbidden {
                    table: "post".into(),
                    action: "change",
                }
            }),
        );
        r.error_pages(layer)
    }

    struct Got {
        status: StatusCode,
        body: String,
        headers: HeaderMap,
    }

    async fn call(app: Router, req: Request<Body>) -> Got {
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        Got {
            status,
            body: String::from_utf8(body.to_vec()).unwrap(),
            headers,
        }
    }

    fn get_req(path: &str, accept: &str, htmx: bool) -> Request<Body> {
        let mut req = Request::get(path).header(header::ACCEPT, accept);
        if htmx {
            req = req.header("HX-Request", "true");
        }
        req.body(Body::empty()).unwrap()
    }

    /// The reference app's cases: page, htmx fragment, text, 404, hidden 5xx, JSON.
    #[tokio::test]
    async fn errors_are_pages_fragments_or_text_by_who_asks() {
        let app = app(ErrorPagesLayer::new());
        let page = call(app.clone(), get_req("/forbidden", "text/html", false)).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN);
        assert!(page.body.contains("<!doctype html>"));
        assert!(
            page.body.contains("Not allowed") && page.body.contains("Ask Bob"),
            "{}",
            page.body
        );

        let frag = call(app.clone(), get_req("/forbidden", "*/*", true)).await;
        assert!(!frag.body.contains("<!doctype") && frag.body.contains("Ask Bob"));
        assert_eq!(frag.headers.get("hx-retarget").unwrap(), "#flash");
        assert_eq!(
            frag.headers.get("hx-reswap").unwrap(),
            "innerHTML show:window:top"
        );

        let text = call(app.clone(), get_req("/forbidden", "*/*", false)).await;
        assert_eq!(text.body, "ask Bob", "other clients keep the body");

        let missing = call(app.clone(), get_req("/nowhere", "text/html", false)).await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
        assert!(missing.body.contains("Not found") && missing.body.contains("/nowhere"));

        let broken = call(app.clone(), get_req("/broken", "text/html", false)).await;
        assert_eq!(broken.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(broken.body.contains("Something went wrong"));
        assert!(
            !broken.body.contains("hunter2"),
            "5xx cause stays in the log"
        );
        let broken = call(app.clone(), get_req("/broken", "*/*", false)).await;
        assert!(!broken.body.contains("hunter2"));

        let json = call(app, get_req("/json", "text/html", false)).await;
        assert_eq!(json.body, r#"{"error":"x"}"#);
    }

    #[test]
    fn accept_is_read_in_any_case() {
        let accept = |v: &'static str| {
            let mut h = HeaderMap::new();
            h.insert(header::ACCEPT, HeaderValue::from_static(v));
            h
        };
        assert!(is_page_load(&accept("Text/HTML, */*")));
        assert!(!is_page_load(&accept("text/html, application/JSON")));
        assert!(!is_page_load(&accept("text/ht")));
        assert!(!is_page_load(&HeaderMap::new()));
    }

    /// What a browser sends for a link or the address bar.
    const PAGE_LOAD: &[(&str, &str)] = &[
        (
            "accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,*/*;q=0.8",
        ),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
    ];

    async fn call_with(app: &Router, method: Method, path: &str, headers: &[(&str, &str)]) -> Got {
        let mut req = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        call(app.clone(), req.body(Body::empty()).unwrap()).await
    }

    /// Error bodies the servers' default layer has to judge.
    fn mixed_errors() -> Router {
        use crate::http::api_errors::ApiError;
        let html = |keep: bool| {
            let res = (
                StatusCode::NOT_FOUND,
                axum::response::Html("<p>the app's own</p>"),
            );
            if keep {
                (KeepBody, res).into_response()
            } else {
                res.into_response()
            }
        };
        Router::new()
            .route("/empty", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/text",
                get(|| async { (StatusCode::BAD_REQUEST, "bad input") }),
            )
            .route(
                "/api",
                get(|| async { ApiError::not_found("no such post") }),
            )
            .route(
                "/worded",
                get(|| async { ApiError::rate_limited_response("slow down", 7) }),
            )
            .route(
                "/json",
                get(|| async { (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "x"}))) }),
            )
            .route("/html", get(move || async move { html(false) }))
            .route("/kept", get(move || async move { html(true) }))
            .route(
                "/long",
                get(|| async { (StatusCode::BAD_REQUEST, "x".repeat(MAX_MESSAGE_BYTES + 1)) }),
            )
            .route(
                "/stream",
                get(|| async {
                    let mut res = Body::from_stream(futures_util::stream::once(async {
                        Ok::<_, std::io::Error>("partial")
                    }))
                    .into_response();
                    *res.status_mut() = StatusCode::BAD_REQUEST;
                    res
                }),
            )
            .route(
                "/gzip",
                get(|| async {
                    (
                        StatusCode::BAD_REQUEST,
                        [("content-encoding", "gzip")],
                        "packed",
                    )
                }),
            )
            .route(
                "/image",
                get(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        [("content-type", "image/png")],
                        "png",
                    )
                }),
            )
            .route(
                "/broken",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "db: password=hunter2") }),
            )
            .route("/ok", get(|| async { "fine" }))
    }

    /// The default layer turns an error into a page only for a page load.
    #[tokio::test]
    async fn navigation_only_dresses_page_loads() {
        let app = mixed_errors().error_pages(ErrorPagesLayer::new().navigation_only());
        let words = [
            ("/empty", "This page doesn't exist"),
            ("/text", "Bad input"),
            // JSON becomes a page only with a `Message`.
            ("/worded", "Slow down"),
        ];
        // Over plain HTTP a browser sends no `Sec-Fetch-*`.
        for headers in [PAGE_LOAD, &PAGE_LOAD[..1]] {
            for (path, want) in words {
                let got = call_with(&app, Method::GET, path, headers).await;
                assert!(got.body.contains("<!doctype html>"), "{path}: {}", got.body);
                let text = got.body.replace("&#x27;", "'").replace("&#39;", "'");
                assert!(text.contains(want), "{path}: {text}");
                assert!(got.headers[header::CACHE_CONTROL]
                    .to_str()
                    .unwrap()
                    .contains("no-store"));
            }
        }
        // A posted form is a page load too.
        let got = call_with(&app, Method::POST, "/ok", PAGE_LOAD).await;
        assert_eq!(got.status, StatusCode::METHOD_NOT_ALLOWED);
        assert!(got.body.contains("Not supported"), "{}", got.body);

        let got = call_with(&app, Method::GET, "/broken", PAGE_LOAD).await;
        assert!(got.body.contains("Something went wrong"), "{}", got.body);
        assert!(!got.body.contains("hunter2"), "the cause is not shown");
    }

    /// Every JSON error of the admin and the console is a page, not only the
    /// ones with words of their own; the app's words win.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn own_pages_gives_json_errors_words() {
        use crate::http::{api_errors::ApiError, error_pages::own_pages};
        let inner = Router::new()
            .route("/plain", get(|| async { ApiError::forbidden("denied") }))
            .route(
                "/worded",
                get(|| async { (Message::new("ask Bob"), ApiError::forbidden("denied")) }),
            )
            .route("/app", get(|| async { axum::Json(json!({"ok": 1})) }));
        let app = own_pages(inner).error_pages(ErrorPagesLayer::new().navigation_only());
        for (path, want) in [("/plain", "Ask an admin"), ("/worded", "Ask Bob")] {
            let got = call_with(&app, Method::GET, path, PAGE_LOAD).await;
            assert_eq!(got.status, StatusCode::FORBIDDEN);
            assert!(got.body.contains(want), "{path}: {}", got.body);
        }
        let got = call_with(&app, Method::GET, "/app", PAGE_LOAD).await;
        assert_eq!(got.body, r#"{"ok":1}"#);
    }

    /// A page route's JSON error becomes a page: the status's words for a
    /// plain refusal, its own for the rest, and the id its log line has.
    #[tokio::test]
    async fn with_page_words_makes_a_json_error_a_page() {
        use crate::http::{api_errors::ApiError, error_pages::with_page_words};
        let route = |e: ApiError| get(move || async move { with_page_words(e.into_response()) });
        let app = Router::new()
            .route("/gone", route(ApiError::not_found("secret-row")))
            .route("/no", route(ApiError::forbidden("permission denied")))
            .route("/bad", route(ApiError::bad_request("unknown action `<b>`")))
            .route("/busy", route(ApiError::service_unavailable("busy-text")))
            .route(
                "/broken",
                route(
                    ApiError::internal("db: password=hunter2")
                        .with_details(json!({"correlation_id": "abc123"})),
                ),
            )
            .error_pages(ErrorPagesLayer::new().navigation_only());
        for (path, want, hidden) in [
            ("/gone", "or it was moved or deleted", "secret-row"),
            ("/no", "Ask an admin for a role", "permission denied"),
            ("/bad", "Unknown action", "<b>"),
            ("/busy", "Try again in a moment", "busy-text"),
            ("/broken", "abc123", "hunter2"),
        ] {
            let got = call_with(&app, Method::GET, path, PAGE_LOAD).await;
            assert!(got.body.contains("<!doctype html>"), "{path}: {}", got.body);
            let text = got.body.replace("&#x27;", "'").replace("&#39;", "'");
            assert!(text.contains(want), "{path}: {text}");
            assert!(!text.contains(hidden), "{path}: {text}");
            let api = call_with(&app, Method::GET, path, &[("accept", "application/json")]).await;
            assert_eq!(api.status, got.status, "{path}");
            assert!(api.body.contains(r#""error":"#), "{path}: {}", api.body);
        }
    }

    /// Everything else is byte for byte what the app sent, headers too.
    #[tokio::test]
    async fn navigation_only_leaves_the_rest_alone() {
        let bare = mixed_errors();
        let app = mixed_errors().error_pages(ErrorPagesLayer::new().navigation_only());
        let same =
            |method: Method, path: &'static str, headers: Vec<(&'static str, &'static str)>| {
                let (bare, app) = (bare.clone(), app.clone());
                async move {
                    let want = call_with(&bare, method.clone(), path, &headers).await;
                    let got = call_with(&app, method, path, &headers).await;
                    assert_eq!(got.status, want.status, "{path} {headers:?}");
                    assert_eq!(got.body, want.body, "{path} {headers:?}");
                    assert_eq!(got.headers, want.headers, "{path} {headers:?}");
                }
            };
        // The app's own answers, also to a page load.
        for path in [
            "/api", "/json", "/html", "/kept", "/long", "/stream", "/gzip", "/image", "/ok",
        ] {
            same(Method::GET, path, PAGE_LOAD.to_vec()).await;
        }
        let html = "text/html,application/xhtml+xml";
        let others: [&[(&str, &str)]; 9] = [
            &[],
            &[("accept", "*/*")],
            &[("accept", "application/json")],
            &[("accept", "application/json, text/html;q=0.5")],
            &[("accept", html), ("hx-request", "true")],
            &[("accept", html), ("x-requested-with", "XMLHttpRequest")],
            &[
                ("accept", html),
                ("sec-fetch-mode", "cors"),
                ("sec-fetch-dest", "empty"),
            ],
            &[
                ("accept", "image/avif,image/webp,*/*;q=0.8"),
                ("sec-fetch-mode", "no-cors"),
                ("sec-fetch-dest", "image"),
            ],
            &[
                ("accept", html),
                ("sec-fetch-mode", "navigate"),
                ("sec-fetch-dest", "object"),
            ],
        ];
        for headers in others {
            for path in ["/empty", "/text", "/api", "/worded", "/broken"] {
                same(Method::GET, path, headers.to_vec()).await;
            }
        }
        for path in ["/empty", "/text", "/api"] {
            same(Method::HEAD, path, PAGE_LOAD.to_vec()).await;
        }
    }

    /// The app's `errors/*.html` are used without `enabled = true`.
    #[tokio::test]
    async fn navigation_only_uses_the_apps_templates() {
        let layer = ErrorPagesLayer::new()
            .navigation_only()
            .templates(tera(&[("errors/404.html", "mine {{ code }}")]));
        let app = mixed_errors().error_pages(layer);
        let got = call_with(&app, Method::GET, "/empty", PAGE_LOAD).await;
        assert_eq!(got.body, "mine 404");
        let got = call_with(&app, Method::GET, "/text", PAGE_LOAD).await;
        assert!(got.body.contains("<!doctype html>"), "no 400 template");
    }

    /// `[errors] enabled`: unset is page loads only, `true` everyone, `false` off.
    #[cfg(feature = "config")]
    #[test]
    fn the_enabled_setting_picks_the_scope() {
        let mut s = crate::config::Settings::default();
        s.errors.templates = Some("no-such-dir".into());
        let scope =
            |s: &crate::config::Settings| ErrorPagesLayer::from_settings(s).map(|l| l.scope);
        assert_eq!(scope(&s), Some(Scope::Navigation));
        s.errors.enabled = Some(true);
        assert_eq!(scope(&s), Some(Scope::Everyone));
        s.errors.enabled = Some(false);
        assert_eq!(scope(&s), None);
    }

    /// A dressed page can carry the user and a CSRF token: no shared cache keeps it.
    #[tokio::test]
    async fn a_dressed_page_is_private_and_varies_on_cookie() {
        let app = app(ErrorPagesLayer::new());
        for (accept, htmx) in [("text/html", false), ("*/*", true)] {
            let got = call(app.clone(), get_req("/nowhere", accept, htmx)).await;
            let cc = got.headers[header::CACHE_CONTROL].to_str().unwrap();
            assert!(cc.contains("private") && cc.contains("no-store"), "{cc}");
            let vary = got.headers[header::VARY]
                .to_str()
                .unwrap()
                .to_ascii_lowercase();
            assert!(vary.contains("cookie"), "{vary}");
        }
    }

    /// A framework router's HTML error page is kept; its plain-text one is dressed.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn own_pages_keep_html_errors_only() {
        let inner = Router::new()
            .route(
                "/form",
                get(|| async {
                    (
                        StatusCode::BAD_REQUEST,
                        axum::response::Html("<form>typed</form>"),
                    )
                }),
            )
            .route(
                "/text",
                get(|| async { (StatusCode::BAD_REQUEST, "bad input") }),
            );
        let app = crate::http::error_pages::own_pages(inner).error_pages(ErrorPagesLayer::new());
        let form = call(app.clone(), get_req("/form", "text/html", false)).await;
        assert_eq!(form.status, StatusCode::BAD_REQUEST);
        assert_eq!(form.body, "<form>typed</form>");
        let frag = call(app.clone(), get_req("/form", "*/*", true)).await;
        assert_eq!(frag.body, "<form>typed</form>");
        let text = call(app, get_req("/text", "text/html", false)).await;
        assert!(text.body.contains("<!doctype html>") && text.body.contains("Bad input"));
    }

    #[tokio::test]
    async fn head_and_keep_body_pass_through() {
        let app = app(ErrorPagesLayer::new());
        let kept = call(app.clone(), get_req("/kept", "text/html", false)).await;
        assert_eq!(kept.body, "<p>mine</p>");
        let head = Request::head("/nowhere")
            .header(header::ACCEPT, "text/html")
            .body(Body::empty())
            .unwrap();
        let head = call(app, head).await;
        assert_eq!(head.status, StatusCode::NOT_FOUND);
        assert!(head.body.is_empty() && head.headers.get(header::CONTENT_TYPE).is_none());
    }

    /// axum's plain-text rejection is the message, first letter up.
    #[tokio::test]
    async fn a_rejection_shows_its_text() {
        let app = app(ErrorPagesLayer::new());
        let req = Request::post("/body")
            .header(header::ACCEPT, "text/html")
            .body(Body::from("{}"))
            .unwrap();
        let got = call(app, req).await;
        assert_eq!(got.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(
            got.body
                .contains("Expected request with `Content-Type: application/json`"),
            "{}",
            got.body
        );
    }

    #[tokio::test]
    async fn the_method_not_allowed_is_dressed() {
        let req = Request::post("/forbidden")
            .header(header::ACCEPT, "text/html")
            .body(Body::empty())
            .unwrap();
        let got = call(app(ErrorPagesLayer::new()), req).await;
        assert_eq!(got.status, StatusCode::METHOD_NOT_ALLOWED);
        assert!(got.body.contains("Not supported"));
    }

    #[tokio::test]
    async fn values_are_escaped() {
        let got = call(
            app(ErrorPagesLayer::new()),
            get_req("/xss", "text/html", false),
        )
        .await;
        assert!(!got.body.contains("<script>alert"), "{}", got.body);
        assert!(got.body.contains("&lt;script&gt;"));
    }

    /// A JSON error with words for a browser (the admin's denials) gets a
    /// page; an API client still gets the JSON.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn an_admin_denial_is_a_page_for_a_browser_only() {
        let app = app(ErrorPagesLayer::new());
        let page = call(app.clone(), get_req("/admin-denied", "text/html", false)).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN);
        assert!(page.body.contains("<!doctype html>") && page.body.contains("Ask an admin"));
        let api = call(app, get_req("/admin-denied", "application/json", false)).await;
        assert!(api.body.contains("permission denied") && !api.body.contains("<!doctype"));
    }

    #[tokio::test]
    async fn overrides_go_code_class_default() {
        let layer = ErrorPagesLayer::new().templates(tera(&[
            ("errors/404.html", "code-page {{ code }}"),
            ("errors/4xx.html", "class-page {{ code }}"),
            ("errors/default.html", "default-page {{ code }}"),
            ("errors/partial.html", "partial {{ message }}"),
        ]));
        let app = app(layer);
        let p = call(app.clone(), get_req("/nowhere", "text/html", false)).await;
        assert_eq!(p.body, "code-page 404");
        let p = call(app.clone(), get_req("/forbidden", "text/html", false)).await;
        assert_eq!(p.body, "class-page 403");
        let p = call(app.clone(), get_req("/broken", "text/html", false)).await;
        assert_eq!(p.body, "default-page 500");
        let p = call(app, get_req("/forbidden", "*/*", true)).await;
        assert_eq!(p.body, "partial Ask Bob");

        let only_default =
            ErrorPagesLayer::new().templates(tera(&[("errors/default.html", "d {{ code }}")]));
        let p = call(
            tests::app(only_default),
            get_req("/nowhere", "text/html", false),
        )
        .await;
        assert_eq!(p.body, "d 404");
    }

    #[tokio::test]
    async fn a_failing_override_falls_back_to_the_built_in_page() {
        let layer =
            ErrorPagesLayer::new().templates(tera(&[("errors/404.html", "{{ nope.nope }}")]));
        let got = call(app(layer), get_req("/nowhere", "text/html", false)).await;
        assert_eq!(got.status, StatusCode::NOT_FOUND);
        assert!(got.body.contains("<!doctype html>") && got.body.contains("Not found"));
    }

    #[tokio::test]
    async fn the_page_gets_csrf_path_and_user_keys() {
        let layer = ErrorPagesLayer::new().templates(tera(&[(
            "errors/default.html",
            "token={{ csrf_token }} path={{ path }} title={{ title }} user={% if user %}yes{% else %}anon{% endif %} su={{ is_superuser }}",
        )]));
        let got = call(app(layer), get_req("/nowhere", "text/html", false)).await;
        let token = got
            .body
            .split("token=")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap();
        assert!(token.len() > 10, "{}", got.body);
        assert!(
            got.body
                .contains("path=/nowhere title=Not found user=anon su=false"),
            "{}",
            got.body
        );
        let cookie = got
            .headers
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            cookie.contains(token),
            "the stamped token rides on the cookie"
        );
    }

    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn framework_layers_inside_it_are_dressed() {
        use crate::middleware::body_limit::{BodyLimitLayer, BodyLimitRouterExt as _};
        use crate::middleware::request_timeout::{
            RequestTimeoutLayer, RequestTimeoutRouterExt as _,
        };
        let app = Router::new()
            .route("/up", axum::routing::post(|| async { "ok" }))
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    "late"
                }),
            )
            .request_timeout(RequestTimeoutLayer::new(std::time::Duration::from_millis(
                20,
            )))
            .body_limit(BodyLimitLayer::new(4))
            .error_pages(ErrorPagesLayer::new());
        let req = Request::post("/up")
            .header(header::ACCEPT, "text/html")
            .header(header::CONTENT_LENGTH, "100")
            .body(Body::from(vec![b'x'; 100]))
            .unwrap();
        let got = call(app.clone(), req).await;
        assert_eq!(got.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(got.body.contains("Too large"), "{}", got.body);
        let got = call(app, get_req("/slow", "text/html", false)).await;
        assert_eq!(got.status, StatusCode::GATEWAY_TIMEOUT);
        assert!(got.body.contains("Took too long"));
    }

    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn a_rate_limit_429_is_dressed_and_keeps_retry_after() {
        use crate::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt as _};
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .rate_limit(RateLimitLayer::global(
                1,
                std::time::Duration::from_secs(60),
            ))
            .error_pages(ErrorPagesLayer::new());
        assert_eq!(
            call(app.clone(), get_req("/", "text/html", false))
                .await
                .status,
            StatusCode::OK
        );
        let got = call(app.clone(), get_req("/", "text/html", false)).await;
        assert_eq!(got.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(got.body.contains("Slow down"), "{}", got.body);
        assert!(got.headers.contains_key(header::RETRY_AFTER));
        let api = call(app, get_req("/", "application/json", false)).await;
        assert!(
            serde_json::from_str::<serde_json::Value>(&api.body).is_ok_and(|v| v.is_object()),
            "API clients keep the JSON"
        );
    }

    #[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
    #[tokio::test]
    async fn a_panic_inside_it_is_a_dressed_500() {
        let routes = Router::new().route(
            "/boom",
            get(|| async {
                if std::hint::black_box(true) {
                    panic!("boom with password=hunter2");
                }
                "unreachable"
            }),
        );
        let app = crate::panic_guard::catch_panics(routes).error_pages(ErrorPagesLayer::new());
        let got = call(app, get_req("/boom", "text/html", false)).await;
        assert_eq!(got.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(got.body.contains("Something went wrong") && !got.body.contains("hunter2"));
    }

    /// A standalone error page inlines the theme and then the project's override.
    #[tokio::test]
    async fn the_error_page_inlines_the_theme_override() {
        crate::styles::set_override_css(".error-probe { --rg-r2: 0px; }").unwrap();
        let got = call(
            app(ErrorPagesLayer::new()),
            get_req("/nowhere", "text/html", false),
        )
        .await;
        crate::styles::set_override_css("").unwrap();
        let theme = got.body.find(".rg-error").expect("theme rules inlined");
        let probe = got.body.find(".error-probe").expect("override inlined");
        assert!(theme < probe, "{}", got.body);
        assert!(
            !got.body.contains("<link rel=\"stylesheet\""),
            "{}",
            got.body
        );
    }

    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn the_inline_style_carries_the_csp_nonce() {
        use crate::middleware::csp_nonce::{CspNonceLayer, CspNonceRouterExt as _};
        let app = app(ErrorPagesLayer::new()).csp_nonce(CspNonceLayer::default());
        let got = call(app, get_req("/nowhere", "text/html", false)).await;
        let nonce = got
            .body
            .split("<style nonce=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(nonce.len() >= 16, "{}", got.body);
    }

    #[cfg(feature = "config")]
    #[tokio::test]
    async fn settings_enable_it_and_name_the_template_root() {
        let mut s = crate::config::Settings::default();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("errors")).unwrap();
        std::fs::write(dir.path().join("errors/404.html"), "app 404 {{ code }}").unwrap();
        s.errors.enabled = Some(true);
        s.errors.templates = Some(dir.path().display().to_string());
        s.errors.htmx_target = Some(String::new());
        s.brand.name = Some("Acme".into());
        let layer = ErrorPagesLayer::from_settings(&s).unwrap();
        let got = call(app(layer.clone()), get_req("/nowhere", "text/html", false)).await;
        assert_eq!(got.body, "app 404 404");
        let got = call(
            app(layer.clone()),
            get_req("/forbidden", "text/html", false),
        )
        .await;
        assert!(
            got.body.contains("Acme"),
            "the built-in page shows the brand"
        );
        let got = call(app(layer), get_req("/forbidden", "*/*", true)).await;
        assert!(got.headers.get("hx-retarget").is_none());
    }

    /// Without the layer nothing changes: the empty 404 stays empty.
    #[tokio::test]
    async fn without_the_layer_responses_are_unchanged() {
        let app = Router::new().fallback(not_found);
        let got = call(app, get_req("/nowhere", "text/html", false)).await;
        assert_eq!(got.status, StatusCode::NOT_FOUND);
        assert!(got.body.is_empty());
    }

    fn set_cookies(h: &HeaderMap) -> Vec<String> {
        h.get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect()
    }

    /// An app CSRF layer with its own cookie name, inside the error pages.
    fn csrf_app() -> Router {
        let csrf = crate::forms::csrf::with_config(crate::forms::csrf::CsrfConfig {
            cookie_name: "app_csrf".into(),
            secure: false,
            ..Default::default()
        });
        Router::new()
            .route("/form", axum::routing::post(|| async { "saved" }))
            .fallback(not_found)
            .layer(csrf)
            .error_pages(
                ErrorPagesLayer::new()
                    .templates(tera(&[("errors/default.html", "token={{ csrf_token }}")])),
            )
    }

    /// The page's token and the one cookie agree, under the app's name.
    fn one_app_cookie(got: &Got) {
        let cookies = set_cookies(&got.headers);
        assert_eq!(cookies.len(), 1, "{cookies:?}");
        let value = cookies[0]
            .strip_prefix("app_csrf=")
            .expect("app's cookie name");
        let value = value.split(';').next().unwrap();
        assert_eq!(got.body, format!("token={value}"));
    }

    #[tokio::test]
    async fn a_csrf_403_sets_one_cookie_under_the_apps_name() {
        let req = Request::post("/form")
            .header(header::ACCEPT, "text/html")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("a=b"))
            .unwrap();
        let got = call(csrf_app(), req).await;
        assert_eq!(got.status, StatusCode::FORBIDDEN);
        one_app_cookie(&got);
    }

    /// The CSRF layer seeds its cookie on the 404; the page reuses that token.
    #[tokio::test]
    async fn a_page_behind_the_csrf_layer_reuses_its_cookie() {
        let got = call(csrf_app(), get_req("/nowhere", "text/html", false)).await;
        assert_eq!(got.status, StatusCode::NOT_FOUND);
        one_app_cookie(&got);
    }

    /// A first visit's built-in 404 has no form, so it sets no cookie.
    #[tokio::test]
    async fn the_built_in_page_sets_no_csrf_cookie() {
        let got = call(
            app(ErrorPagesLayer::new()),
            get_req("/nowhere", "text/html", false),
        )
        .await;
        assert!(set_cookies(&got.headers).is_empty(), "{:?}", got.headers);
        let partial = call(
            app(ErrorPagesLayer::new()),
            get_req("/nowhere", "*/*", true),
        )
        .await;
        assert!(set_cookies(&partial.headers).is_empty());
    }

    /// A template without a form sets no cookie either.
    #[tokio::test]
    async fn a_template_without_csrf_sets_no_cookie() {
        let layer =
            ErrorPagesLayer::new().templates(tera(&[("errors/default.html", "plain {{ code }}")]));
        let got = call(app(layer), get_req("/nowhere", "text/html", false)).await;
        assert_eq!(got.body, "plain 404");
        assert!(set_cookies(&got.headers).is_empty());
    }

    /// Every inspected error varies on Accept/HX-Request, passthroughs too,
    /// merged with the handler's own Vary.
    #[tokio::test]
    async fn errors_vary_on_accept_and_hx_request() {
        let app = Router::new()
            .route(
                "/json",
                get(|| async {
                    (
                        StatusCode::BAD_REQUEST,
                        [(header::VARY, "Origin")],
                        axum::Json(json!({"e": 1})),
                    )
                }),
            )
            .fallback(not_found)
            .error_pages(ErrorPagesLayer::new());
        for path in ["/json", "/nowhere"] {
            let got = call(app.clone(), get_req(path, "application/json", false)).await;
            let vary: Vec<String> = got
                .headers
                .get_all(header::VARY)
                .iter()
                .flat_map(|v| {
                    v.to_str()
                        .unwrap()
                        .split(',')
                        .map(|t| t.trim().to_ascii_lowercase())
                        .collect::<Vec<_>>()
                })
                .collect();
            for want in ["accept", "hx-request"] {
                assert_eq!(
                    vary.iter().filter(|t| *t == want).count(),
                    1,
                    "{path}: {vary:?}"
                );
            }
            if path == "/json" {
                assert!(vary.contains(&"origin".to_owned()), "{vary:?}");
            }
        }
    }

    /// A replaced body drops the validators and range of the old one.
    #[tokio::test]
    async fn a_replaced_body_drops_etag_last_modified_and_range() {
        let app = Router::new()
            .route(
                "/gone",
                get(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        [
                            (header::ETAG, "\"abc\""),
                            (header::LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT"),
                            (header::CONTENT_RANGE, "bytes 0-1/2"),
                        ],
                        "gone",
                    )
                }),
            )
            .error_pages(ErrorPagesLayer::new());
        let got = call(app, get_req("/gone", "text/html", false)).await;
        assert!(got.body.contains("<!doctype html>"));
        for h in [header::ETAG, header::LAST_MODIFIED, header::CONTENT_RANGE] {
            assert!(got.headers.get(&h).is_none(), "{h} kept");
        }
    }
}
