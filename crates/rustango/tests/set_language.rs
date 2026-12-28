//! `set_language_router`: which codes it takes, the cookie it writes, where it
//! sends the browser, and the list a switcher template loops over.

#![cfg(feature = "template_views")]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, Response, StatusCode};
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt as _;
use rustango::forms::csrf;
use rustango::i18n::middleware::{ActiveLocale, LocaleMiddleware};
use rustango::i18n::tera_tags;
use rustango::i18n::{set_language_router, Locale, Translator, SET_LANGUAGE_PATH};
use rustango::templates::extensions::html_tera;
use tera::Context;
use tower::ServiceExt as _;

const LANGUAGES: &[&str] = &["en", "fr", "pt-BR"];

fn app() -> Router {
    Router::new()
        .route("/", get(|l: ActiveLocale| async move { l.0 }))
        .merge(set_language_router(LANGUAGES))
        .layer(LocaleMiddleware::new(LANGUAGES))
}

fn post(form: &str) -> Request<Body> {
    Request::post(SET_LANGUAGE_PATH)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.to_owned()))
        .unwrap()
}

async fn send(app: Router, form: &str) -> Response<Body> {
    app.oneshot(post(form)).await.unwrap()
}

fn header_of(res: &Response<Body>, name: header::HeaderName) -> &str {
    res.headers()
        .get(name)
        .map_or("", |v| v.to_str().expect("ascii"))
}

async fn text(res: Response<Body>) -> String {
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The choice comes back on the next request, over the browser's own list.
#[tokio::test]
async fn the_choice_is_remembered() {
    let res = send(app(), "lang=fr&next=%2Fabout%3Fa%3D1").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(header_of(&res, header::LOCATION), "/about?a=1");
    let cookie = header_of(&res, header::SET_COOKIE).to_owned();
    let pair = cookie.split(';').next().unwrap();
    let req = Request::get("/")
        .header(header::COOKIE, pair)
        .header(header::ACCEPT_LANGUAGE, "en")
        .body(Body::empty())
        .unwrap();
    assert_eq!(text(app().oneshot(req).await.unwrap()).await, "fr");
}

/// The attributes of the framework's other cookies, for a year, site-wide.
#[tokio::test]
async fn the_cookie_is_shaped_like_the_other_ones() {
    let res = send(app(), "lang=fr").await;
    let cookie = header_of(&res, header::SET_COOKIE);
    for part in ["HttpOnly", "SameSite=Lax", "Path=/", "Max-Age=31536000"] {
        assert!(cookie.contains(part), "no {part}: {cookie}");
    }
    assert_eq!(
        cookie.contains("Secure"),
        rustango::auth::signed_cookie::secure_cookies(),
        "{cookie}"
    );
}

/// `pt_BR` and `pt-br` are `pt-BR`; the list's spelling is stored.
#[tokio::test]
async fn a_code_is_read_like_the_middleware_reads_it() {
    for lang in ["pt-BR", "pt_BR", "pt-br", "PT-BR", "+pt-BR+"] {
        let res = send(app(), &format!("lang={lang}")).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "{lang}");
        let cookie = header_of(&res, header::SET_COOKIE);
        let value = cookie.split(';').next().unwrap().split_once('=').unwrap().1;
        assert_eq!(Locale::new(value), Locale::new("pt-BR"), "{lang}: {cookie}");
    }
}

/// Unknown, empty and odd codes set no cookie.
#[tokio::test]
async fn a_language_not_offered_is_refused() {
    for lang in [
        "de",
        "",
        "+",
        "pt",
        "fr-CA",
        "fr%3B+Domain%3Devil.example",
        "fr%0D%0ASet-Cookie%3A+a%3Db",
        "%00",
        "en%2Cfr",
        "..%2F..",
        "%D8%B9%D8%B1%D8%A8%D9%8A",
    ] {
        let res = send(app(), &format!("lang={lang}&next=/")).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{lang}");
        assert_eq!(header_of(&res, header::SET_COOKIE), "", "{lang}");
    }
    let long = "a".repeat(100_000);
    assert_eq!(
        send(app(), &format!("lang={long}")).await.status(),
        StatusCode::BAD_REQUEST
    );
    let res = send(app(), "next=/").await;
    assert!(
        res.status().is_client_error(),
        "no `lang`: {}",
        res.status()
    );
    assert_eq!(header_of(&res, header::SET_COOKIE), "");
    // An empty list offers nothing.
    let none = set_language_router(&[]);
    assert_eq!(
        send(none, "lang=en").await.status(),
        StatusCode::BAD_REQUEST
    );
}

/// Only a path of this site is followed.
#[tokio::test]
async fn a_hostile_next_goes_to_the_front_page() {
    for next in [
        "https%3A%2F%2Fevil.example%2F",
        "%2F%2Fevil.example",
        "%2F%5Cevil.example",
        "%5C%5Cevil.example",
        "%2F%09%2Fevil.example",
        "javascript%3Aalert(1)",
        "http%3Aevil.example",
        "%2Fa%0D%0ASet-Cookie%3A+x%3Dy",
        "evil.example",
        "",
        "+",
    ] {
        let res = send(app(), &format!("lang=fr&next={next}")).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "{next}");
        assert_eq!(header_of(&res, header::LOCATION), "/", "{next}");
        assert_eq!(res.headers().get_all(header::SET_COOKIE).iter().count(), 1);
    }
    let res = send(app(), "lang=fr").await;
    assert_eq!(header_of(&res, header::LOCATION), "/", "no next");
}

/// A `GET` link cannot switch the language.
#[tokio::test]
async fn it_answers_only_a_post() {
    let req = Request::get(format!("{SET_LANGUAGE_PATH}?lang=fr"))
        .body(Body::empty())
        .unwrap();
    let res = app().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
}

/// The middleware's own cookie name is the one written.
#[tokio::test]
async fn the_cookie_name_comes_from_the_middleware() {
    let with = |m: LocaleMiddleware| set_language_router(LANGUAGES).layer(m);
    let named = LocaleMiddleware::new(LANGUAGES).cookie_name("site_lang".to_owned());
    let res = send(with(named), "lang=fr").await;
    assert!(header_of(&res, header::SET_COOKIE).starts_with("site_lang=fr;"));
    // No middleware around the router: the name it has by default.
    let res = send(set_language_router(LANGUAGES), "lang=fr").await;
    assert!(header_of(&res, header::SET_COOKIE).starts_with("django_language=fr;"));
    // One that reads no cookie: the choice cannot be kept, and that is an error.
    let deaf = LocaleMiddleware::new(LANGUAGES).cookie_name(None);
    let res = send(with(deaf), "lang=fr").await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(header_of(&res, header::SET_COOKIE), "");
}

/// The app's CSRF layer checks the form like any other.
#[tokio::test]
async fn the_csrf_layer_guards_it() {
    let app = app().layer(csrf::layer());
    let res = send(app.clone(), "lang=fr&next=/").await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(!header_of(&res, header::SET_COOKIE).contains("fr"));

    let token = csrf::ensure_token(&axum::http::HeaderMap::new(), "rustango_csrf").0;
    let mut req = post(&format!("lang=fr&next=/about&_csrf={token}"));
    let cookie = format!("rustango_csrf={token}").parse().unwrap();
    req.headers_mut().insert(header::COOKIE, cookie);
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(header_of(&res, header::LOCATION), "/about");
}

/// A code that could break out of the cookie never mounts.
#[test]
fn an_odd_code_refuses_to_mount() {
    for bad in ["", "e n", "en;", "en=1", "ñ", "en\n"] {
        let mounted = std::panic::catch_unwind(|| set_language_router(&["en", bad]));
        assert!(mounted.is_err(), "{bad:?} mounted");
    }
}

const SWITCHER: &str = "{% for l in available_languages() %}\
    {{ l.code }}|{{ l.native_name }}|{{ l.direction }};{% endfor %}";

fn languages(tera: &tera::Tera) -> String {
    tera.render_str(SWITCHER, &Context::new(), true).unwrap()
}

/// The catalogs' locales and the default one, each once, in a fixed order.
#[test]
fn a_switcher_lists_the_translators_languages() {
    let mut tera = html_tera();
    assert_eq!(languages(&tera), "en|English|ltr;", "no catalog yet");
    let translator = ["he", "fr", "ar", "en"]
        .into_iter()
        .fold(Translator::new(Locale::new("en")), |t, l| {
            t.add_locale(Locale::new(l), [].into())
        });
    tera_tags::register(&mut tera, Arc::new(translator));
    assert_eq!(
        languages(&tera),
        "ar|العربية|rtl;en|English|ltr;fr|français|ltr;he|עברית|rtl;"
    );
}

/// `register_languages` keeps the app's order; a language nobody named shows
/// its code.
#[test]
fn a_switcher_takes_the_apps_own_list() {
    let mut tera = html_tera();
    tera_tags::register_languages(&mut tera, &["fr", "en", "tlh"]);
    assert_eq!(
        languages(&tera),
        "fr|français|ltr;en|English|ltr;tlh|tlh|ltr;"
    );
    tera_tags::register_languages(&mut tera, &[]);
    assert_eq!(languages(&tera), "");
}
