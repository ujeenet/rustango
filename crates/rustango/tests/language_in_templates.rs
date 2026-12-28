//! `LANG` and `LANG_DIR` in templates: there when `LocaleMiddleware` ran, the
//! app's own value first, and nothing without the middleware.

#![cfg(feature = "template_views")]

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Extension;
use axum::http::{header, request::Parts, Request};
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt as _;
use rustango::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _};
use rustango::http::shortcuts::{render, render_to_string};
use rustango::i18n::middleware::LocaleMiddleware;
use rustango::i18n::tera_tags::insert_language;
use rustango::templates::extensions::html_tera;
use rustango::templates::views::{ExtraContext, TemplateView};
use tera::{Context, Tera};
use tower::ServiceExt as _;

const PAGE: &str = "[{{ LANG | default(value=\"-\") }}/{{ LANG_DIR | default(value=\"-\") }}]";

fn tera() -> Arc<Tera> {
    let mut tera = html_tera();
    tera.add_raw_templates([("page.html", PAGE), ("errors/404.html", PAGE)])
        .unwrap();
    Arc::new(tera)
}

fn locale() -> LocaleMiddleware {
    LocaleMiddleware::new(&["en", "fr", "ar"])
}

async fn get_as(app: Router, lang: &str) -> String {
    let req = Request::get("/")
        .header(header::ACCEPT_LANGUAGE, lang)
        .header(header::ACCEPT, "text/html")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Sets `LANG` for a request that asks for it, as an app's processor may.
fn forced_language(parts: &Parts) -> HashMap<String, serde_json::Value> {
    let lang = parts.headers.get("x-lang").map(|v| v.to_str().unwrap());
    lang.map(|l| ("LANG".to_owned(), l.into()))
        .into_iter()
        .collect()
}
rustango::register_template_context_processor!(forced_language);

#[tokio::test]
async fn a_template_view_knows_the_language() {
    let app = TemplateView::new("page.html").router("/", tera());
    assert_eq!(get_as(app.clone(), "fr").await, "[-/-]", "no middleware");
    let app = app.layer(locale());
    assert_eq!(get_as(app.clone(), "fr-CA").await, "[fr/ltr]");
    assert_eq!(get_as(app.clone(), "ar").await, "[ar/rtl]");
    assert_eq!(get_as(app, "de").await, "[en/ltr]", "the default");
}

/// Whoever sets `LANG` first keeps it, and `LANG_DIR` follows that value.
#[tokio::test]
async fn the_apps_own_value_wins() {
    let by_view = TemplateView::new("page.html").context_value("LANG", "ar");
    let app = by_view.router("/", tera()).layer(locale());
    assert_eq!(get_as(app, "fr").await, "[ar/rtl]", "the view's context");

    let mut extra = Context::new();
    extra.insert("LANG_DIR", "auto");
    let app = TemplateView::new("page.html")
        .router("/", tera())
        .layer(Extension(ExtraContext(extra)))
        .layer(locale());
    assert_eq!(get_as(app, "ar").await, "[ar/auto]", "ExtraContext");

    let app = TemplateView::new("page.html")
        .router("/", tera())
        .layer(locale());
    let req = Request::get("/").header("x-lang", "ar");
    let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"[ar/rtl]", "a context processor");
}

/// `shortcuts::render` takes no request and still knows it; a string for a
/// mail does not take the visitor's language.
#[tokio::test]
async fn render_knows_it_and_render_to_string_does_not() {
    let page = || async { render(&tera(), "page.html", &Context::new()) };
    let app = Router::new().route("/", get(page));
    assert_eq!(get_as(app.clone(), "ar").await, "[-/-]", "no middleware");
    assert_eq!(get_as(app.layer(locale()), "ar").await, "[ar/rtl]");

    let own = || async {
        let mut ctx = Context::new();
        ctx.insert("LANG", "fr");
        render(&tera(), "page.html", &ctx)
    };
    let app = Router::new().route("/", get(own)).layer(locale());
    assert_eq!(get_as(app, "ar").await, "[fr/ltr]");

    let mail = || async { render_to_string(&tera(), "page.html", &Context::new()).unwrap() };
    let app = Router::new().route("/", get(mail)).layer(locale());
    assert_eq!(get_as(app, "ar").await, "[-/-]");
}

/// Two requests at once do not see each other's language.
#[tokio::test]
async fn requests_do_not_share_a_language() {
    let page = || async {
        tokio::task::yield_now().await;
        render(&tera(), "page.html", &Context::new())
    };
    let app = Router::new().route("/", get(page)).layer(locale());
    let asks: Vec<_> = (0..40)
        .map(|i| {
            let app = app.clone();
            tokio::spawn(async move {
                let (lang, want) = [("fr", "[fr/ltr]"), ("ar", "[ar/rtl]")][i % 2];
                assert_eq!(get_as(app, lang).await, want);
            })
        })
        .collect();
    for ask in asks {
        ask.await.expect("one language per request");
    }
}

/// An error page knows it with the middleware on either side.
#[tokio::test]
async fn an_error_page_knows_the_language() {
    let pages = || ErrorPagesLayer::new().templates(tera());
    let missing = || Router::new().route("/there", get(|| async { "ok" }));
    let app = missing().error_pages(pages());
    assert_eq!(get_as(app, "ar").await, "[-/-]", "no middleware");
    let app = missing().layer(locale()).error_pages(pages());
    assert_eq!(get_as(app, "ar").await, "[ar/rtl]", "middleware inside");
    let app = missing().error_pages(pages()).layer(locale());
    assert_eq!(get_as(app, "ar").await, "[ar/rtl]", "middleware outside");
}

/// A job names its reader's language.
#[test]
fn a_mail_names_its_language() {
    let mut ctx = Context::new();
    insert_language(&mut ctx, "ar");
    assert_eq!(tera().render("page.html", &ctx).unwrap(), "[ar/rtl]");
    insert_language(&mut ctx, "fr");
    assert_eq!(
        tera().render("page.html", &ctx).unwrap(),
        "[ar/rtl]",
        "what is there stays"
    );
    let mut ctx = Context::new();
    insert_language(&mut ctx, "");
    assert_eq!(tera().render("page.html", &ctx).unwrap(), "[/ltr]");
}

/// `html_tera` has `translate` without a catalog; the app's own replaces it.
#[test]
fn translate_works_before_there_is_a_catalog() {
    use rustango::i18n::{tera_tags, Locale, Translator};
    let source = "{{ translate(key=\"Save\", locale=LANG | default(value=\"en\")) }}";
    let mut tera = html_tera();
    let ctx = Context::new();
    assert_eq!(tera.render_str(source, &ctx, true).unwrap(), "Save");
    let fr = [("Save".to_owned(), "Enregistrer".to_owned())].into();
    let translator = Translator::new(Locale::new("en")).add_locale(Locale::new("fr"), fr);
    tera_tags::register(&mut tera, Arc::new(translator));
    let mut ctx = Context::new();
    insert_language(&mut ctx, "fr");
    assert_eq!(tera.render_str(source, &ctx, true).unwrap(), "Enregistrer");
}
