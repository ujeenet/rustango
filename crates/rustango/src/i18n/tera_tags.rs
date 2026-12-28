//! Tera bindings for `rustango::i18n::Translator` — translate strings
//! from inside a template.
//!
//! Tera only extends with filters and functions, never with custom
//! block tags, so translation is exposed as a `translate` function and
//! a `translate` filter. Both cover the common cases:
//!
//! ```ignore
//! use std::sync::Arc;
//! use rustango::i18n::{Translator, Locale};
//!
//! let translator = Arc::new(
//!     Translator::new(Locale::new("en"))
//!         .add_locale(Locale::new("en"), [
//!             ("welcome".to_owned(), "Welcome, {name}!".to_owned()),
//!         ].into())
//! );
//! let mut tera = tera::Tera::default();
//! rustango::i18n::tera_tags::register(&mut tera, Arc::clone(&translator));
//!
//! // A page of a request gets `LANG` by itself; see below.
//! let mut ctx = tera::Context::new();
//! ctx.insert("LANG", "en");
//!
//! // Now templates can call:
//! //   {{ translate(key="welcome", locale=LANG, name=user.name) }}
//! //   {{ "welcome" | translate(locale=LANG, name=user.name) }}
//! ```
//!
//! ## Convention: `LANG` / `TIME_ZONE` context keys
//!
//! The active locale travels in the context key `LANG`, its direction in
//! `LANG_DIR`, and the active timezone in `TIME_ZONE`. When
//! [`super::middleware::LocaleMiddleware`] ran, the template views,
//! `http::shortcuts::render`, the context processors and the error pages
//! insert the first two. A job or a mail calls [`insert_language`]; your
//! code inserts `TIME_ZONE`.
//!
//! ## Pluralization
//!
//! `translate_plural` picks the plural form with the locale's CLDR
//! rule:
//!
//! ```jinja
//! {{ translate_plural(key="Deleted {count} page(s).", n=num, locale=LANG, count=num) }}
//! ```
//!
//! The catalog stores a per-category object per key
//! (`{"one": …, "few": …, "many": …, "other": …}`); the form is chosen by the
//! locale's rule. See [`crate::i18n::plural_category`] /
//! [`crate::i18n::Translator::translate_plural`].
//!
//! ## Not supported
//!
//! There is no block form that wraps a chunk of template text, and
//! no block that switches locale for its body. Translate such text in
//! handler code and pass the result through the context.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tera::{Kwargs, State, Tera};

use super::{Locale, Translator};

/// Register the i18n filter + function on `tera`. Both forms share
/// the same translator instance; clone it cheaply on each call via
/// the `Arc`.
pub fn register(tera: &mut Tera, translator: Arc<Translator>) {
    register_with(tera, move || Arc::clone(&translator));
}

/// [`register`] with the translator looked up on every call, so one `Tera`
/// can render each tenant's catalog (e.g. from a task-local set per request).
pub fn register_with(
    tera: &mut Tera,
    resolve: impl Fn() -> Arc<Translator> + Send + Sync + 'static,
) {
    let resolve: Arc<dyn Fn() -> Arc<Translator> + Send + Sync> = Arc::new(resolve);
    let t_fn = Arc::clone(&resolve);
    tera.register_function(
        "translate",
        crate::text::tera_adapter::adapt_function(
            move |args: &HashMap<String, Value>| -> crate::text::tera_adapter::Result<Value> {
                let key = args.get("key").and_then(Value::as_str).ok_or_else(|| {
                    crate::text::tera_adapter::Error::msg(
                        "translate(): missing required `key` argument",
                    )
                })?;
                Ok(Value::String(do_translate(&t_fn(), key, args)))
            },
        ),
    );

    let t_filter = Arc::clone(&resolve);
    tera.register_filter(
        "translate",
        crate::text::tera_adapter::adapt_filter(
            move |value: &Value,
                  args: &HashMap<String, Value>|
                  -> crate::text::tera_adapter::Result<Value> {
                let key = value.as_str().ok_or_else(|| {
                    crate::text::tera_adapter::Error::msg(
                        "translate filter: input must be a string (the translation key)",
                    )
                })?;
                Ok(Value::String(do_translate(&t_filter(), key, args)))
            },
        ),
    );

    // Count-aware translation (CLDR plural rules). Selects the plural
    // form for `n` in the active locale, then interpolates the remaining args.
    // Pass the count itself (commonly as `count`) so the chosen form's
    // `{count}` placeholder fills in:
    //
    //   {{ translate_plural(key="Deleted {count} page(s).", n=num, locale=LANG, count=num) }}
    //
    // A missing plural entry falls back to the scalar source string (with
    // `{count}` interpolated), so English / untranslated keys still render.
    let t_languages = Arc::clone(&resolve);
    let t_plural = resolve;
    tera.register_function(
        "translate_plural",
        crate::text::tera_adapter::adapt_function(
            move |args: &HashMap<String, Value>| -> crate::text::tera_adapter::Result<Value> {
                let key = args.get("key").and_then(Value::as_str).ok_or_else(|| {
                    crate::text::tera_adapter::Error::msg(
                        "translate_plural(): missing required `key` argument",
                    )
                })?;
                let n = args.get("n").and_then(Value::as_i64).ok_or_else(|| {
                    crate::text::tera_adapter::Error::msg(
                        "translate_plural(): missing required integer `n` argument",
                    )
                })?;
                let locale = args.get("locale").and_then(Value::as_str).unwrap_or("");
                let interp = collect_interp(args, &["key", "n", "locale"]);
                let interp_refs: Vec<(&str, &str)> =
                    interp.iter().map(|(k, v)| (*k, &**v)).collect();
                Ok(Value::String(t_plural().translate_plural(
                    locale,
                    key,
                    n,
                    &interp_refs,
                )))
            },
        ),
    );

    // The switcher's list: every locale with a catalog, plus the default.
    tera.register_function("available_languages", move |_: Kwargs, _: &State| {
        languages_value(&t_languages().offered())
    });

    // RTL layout support — two ways to ask for the locale's direction:
    //
    //   {{ get_text_direction(locale=LANG) }}    → "ltr" / "rtl"
    //   {{ is_rtl(locale=LANG) }}                → true / false
    //
    // Templates can then write:
    //   <html dir="{{ get_text_direction(locale=LANG) }}">
    //   {% if is_rtl(locale=LANG) %}<link rel="stylesheet" href="rtl.css">{% endif %}
    tera.register_function(
        "get_text_direction",
        crate::text::tera_adapter::adapt_function(
            |args: &HashMap<String, Value>| -> crate::text::tera_adapter::Result<Value> {
                let locale = args.get("locale").and_then(Value::as_str).unwrap_or("");
                Ok(Value::String(super::text_direction(locale).to_owned()))
            },
        ),
    );
    tera.register_function(
        "is_rtl",
        crate::text::tera_adapter::adapt_function(
            |args: &HashMap<String, Value>| -> crate::text::tera_adapter::Result<Value> {
                let locale = args.get("locale").and_then(Value::as_str).unwrap_or("");
                Ok(Value::Bool(super::is_rtl_language(locale)))
            },
        ),
    );

    // Language picker helpers (sibling to RTL detection above).
    //
    //   {{ language_display_name(locale=LANG) }}   → "Arabic"
    //   {{ language_native_name(locale=LANG) }}    → "العربية"
    //
    // Typical pairing in a picker template:
    //   <option value="{{ code }}" dir="{{ get_text_direction(locale=code) }}">
    //     {{ language_native_name(locale=code) }} — {{ language_display_name(locale=code) }}
    //   </option>
    tera.register_function(
        "language_display_name",
        crate::text::tera_adapter::adapt_function(
            |args: &HashMap<String, Value>| -> crate::text::tera_adapter::Result<Value> {
                let locale = args.get("locale").and_then(Value::as_str).unwrap_or("");
                Ok(Value::String(
                    super::language_display_name(locale).to_owned(),
                ))
            },
        ),
    );
    tera.register_function(
        "language_native_name",
        crate::text::tera_adapter::adapt_function(
            |args: &HashMap<String, Value>| -> crate::text::tera_adapter::Result<Value> {
                let locale = args.get("locale").and_then(Value::as_str).unwrap_or("");
                Ok(Value::String(
                    super::language_native_name(locale).to_owned(),
                ))
            },
        ),
    );
}

/// Put `locale` into `ctx` as `LANG`, and its text direction as `LANG_DIR`.
/// What `ctx` already holds stays, and `LANG_DIR` follows the `LANG` in it.
///
/// Pages of a request get both by themselves; call this where there is no
/// request, such as a job or a mail:
///
/// ```
/// let mut ctx = rustango::templates::tera::Context::new();
/// rustango::i18n::tera_tags::insert_language(&mut ctx, "ar");
/// assert_eq!(ctx.get("LANG_DIR").and_then(|v| v.as_str()), Some("rtl"));
/// ```
pub fn insert_language(ctx: &mut tera::Context, locale: &str) {
    if !ctx.contains_key("LANG") {
        ctx.insert("LANG", locale);
    }
    if !ctx.contains_key("LANG_DIR") {
        let lang = ctx.get("LANG").and_then(tera::Value::as_str);
        let direction = super::text_direction(lang.unwrap_or(locale));
        ctx.insert("LANG_DIR", direction);
    }
}

/// Make `available_languages()` list exactly `languages`, in this order. Call
/// it after [`register`], which lists the locales of its translator.
///
/// Each entry has `code`, `native_name` and `direction` (`ltr` or `rtl`):
///
/// ```jinja
/// {% for l in available_languages() %}
///   <button name="lang" value="{{ l.code }}" dir="{{ l.direction }}">{{ l.native_name }}</button>
/// {% endfor %}
/// ```
pub fn register_languages(tera: &mut Tera, languages: &[&str]) {
    let languages: Vec<String> = languages
        .iter()
        .map(|l| Locale::new(*l).as_str().to_owned())
        .collect();
    tera.register_function("available_languages", move |_: Kwargs, _: &State| {
        languages_value(&languages)
    });
}

/// One switcher entry per code; a language without a known name shows its code.
fn languages_value(codes: &[String]) -> tera::Value {
    let list: Vec<Value> = codes
        .iter()
        .map(|code| {
            let info = super::locale_info(code);
            serde_json::json!({
                "code": code,
                "native_name": if info.known { info.native_name } else { code },
                "direction": info.direction,
            })
        })
        .collect();
    tera::Value::from_serializable(&list)
}

/// Shared body for the function + filter shapes — extract the locale
/// arg, collect every other string arg as an interpolation pair, and
/// dispatch to [`Translator::translate`]. Non-string args are
/// silently dropped — only string placeholders are substituted.
fn do_translate(translator: &Translator, key: &str, args: &HashMap<String, Value>) -> String {
    let locale = args.get("locale").and_then(Value::as_str).unwrap_or("");
    let interp = collect_interp(args, &["key", "locale"]);
    let interp_refs: Vec<(&str, &str)> = interp.iter().map(|(k, v)| (*k, &**v)).collect();
    translator.translate(locale, key, &interp_refs)
}

/// Collect string-valued interpolation args from a Tera call, excluding the
/// control keys in `exclude` (e.g. `key` / `locale` / `n`). Strings are
/// borrowed; numbers / bools render via `Display` so `count=3` interpolates
/// as `"3"`; other value kinds are dropped.
fn collect_interp<'a>(
    args: &'a HashMap<String, Value>,
    exclude: &[&str],
) -> Vec<(&'a str, std::borrow::Cow<'a, str>)> {
    use std::borrow::Cow;
    args.iter()
        .filter(|(k, _)| !exclude.contains(&k.as_str()))
        .filter_map(|(k, v)| {
            let rendered = match v {
                Value::String(s) => Cow::Borrowed(s.as_str()),
                Value::Number(n) => Cow::Owned(n.to_string()),
                Value::Bool(b) => Cow::Owned(b.to_string()),
                _ => return None,
            };
            Some((k.as_str(), rendered))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tera::Context;

    fn make_translator() -> Arc<Translator> {
        let mut en = HashMap::new();
        en.insert("welcome".to_owned(), "Welcome, {name}!".to_owned());
        en.insert(
            "items_count".to_owned(),
            "You have {count} items".to_owned(),
        );
        en.insert("plain".to_owned(), "Hello world".to_owned());
        let mut fr = HashMap::new();
        fr.insert("welcome".to_owned(), "Bienvenue, {name} !".to_owned());
        fr.insert("plain".to_owned(), "Bonjour le monde".to_owned());
        Arc::new(
            Translator::new(Locale::new("en"))
                .add_locale(Locale::new("en"), en)
                .add_locale(Locale::new("fr"), fr),
        )
    }

    fn render(template: &str, ctx: &Context, translator: Arc<Translator>) -> String {
        let mut tera = Tera::default();
        register(&mut tera, translator);
        tera.add_raw_template("t", template).unwrap();
        tera.render("t", ctx).unwrap()
    }

    #[test]
    fn translate_function_with_key_only() {
        let out = render(
            r#"{{ translate(key="plain", locale="en") }}"#,
            &Context::new(),
            make_translator(),
        );
        assert_eq!(out, "Hello world");
    }

    #[test]
    fn translate_function_with_interpolation() {
        let out = render(
            r#"{{ translate(key="welcome", locale="en", name="Alice") }}"#,
            &Context::new(),
            make_translator(),
        );
        assert_eq!(out, "Welcome, Alice!");
    }

    #[test]
    fn translate_function_picks_locale() {
        let out = render(
            r#"{{ translate(key="welcome", locale="fr", name="Alice") }}"#,
            &Context::new(),
            make_translator(),
        );
        assert_eq!(out, "Bienvenue, Alice !");
    }

    #[test]
    fn translate_function_falls_back_to_default_locale() {
        let out = render(
            r#"{{ translate(key="items_count", locale="fr", count=5) }}"#,
            &Context::new(),
            make_translator(),
        );
        // fr catalog has no `items_count` → falls back to en.
        assert_eq!(out, "You have 5 items");
    }

    #[test]
    fn translate_function_uses_lang_context_key() {
        let mut ctx = Context::new();
        ctx.insert("LANG", "fr");
        let out = render(
            r#"{{ translate(key="plain", locale=LANG) }}"#,
            &ctx,
            make_translator(),
        );
        assert_eq!(out, "Bonjour le monde");
    }

    #[test]
    fn translate_filter_with_string_literal_key() {
        let out = render(
            r#"{{ "welcome" | translate(locale="en", name="Bob") }}"#,
            &Context::new(),
            make_translator(),
        );
        assert_eq!(out, "Welcome, Bob!");
    }

    #[test]
    fn translate_filter_with_variable_key_from_context() {
        let mut ctx = Context::new();
        ctx.insert("KEY", "plain");
        let out = render(
            r#"{{ KEY | translate(locale="en") }}"#,
            &ctx,
            make_translator(),
        );
        assert_eq!(out, "Hello world");
    }

    #[test]
    fn translate_function_with_numeric_arg_interpolates_display() {
        let out = render(
            r#"{{ translate(key="items_count", locale="en", count=42) }}"#,
            &Context::new(),
            make_translator(),
        );
        assert_eq!(out, "You have 42 items");
    }

    #[test]
    fn translate_function_returns_key_when_missing() {
        let out = render(
            r#"{{ translate(key="missing_key", locale="en") }}"#,
            &Context::new(),
            make_translator(),
        );
        assert_eq!(out, "missing_key");
    }

    // ---- RTL helpers in templates ----

    #[test]
    fn get_text_direction_returns_rtl_for_arabic() {
        let mut ctx = Context::new();
        ctx.insert("LANG", "ar");
        let out = render(
            r#"<html dir="{{ get_text_direction(locale=LANG) }}">"#,
            &ctx,
            make_translator(),
        );
        assert_eq!(out, r#"<html dir="rtl">"#);
    }

    #[test]
    fn get_text_direction_returns_ltr_for_english() {
        let mut ctx = Context::new();
        ctx.insert("LANG", "en");
        let out = render(
            r#"<html dir="{{ get_text_direction(locale=LANG) }}">"#,
            &ctx,
            make_translator(),
        );
        assert_eq!(out, r#"<html dir="ltr">"#);
    }

    #[test]
    fn is_rtl_function_branches_on_locale() {
        let mut ctx = Context::new();
        ctx.insert("LANG", "he-IL");
        let out = render(
            r#"{% if is_rtl(locale=LANG) %}RTL{% else %}LTR{% endif %}"#,
            &ctx,
            make_translator(),
        );
        assert_eq!(out, "RTL");

        ctx.insert("LANG", "en-US");
        let out = render(
            r#"{% if is_rtl(locale=LANG) %}RTL{% else %}LTR{% endif %}"#,
            &ctx,
            make_translator(),
        );
        assert_eq!(out, "LTR");
    }

    #[test]
    fn language_display_name_in_template() {
        let mut ctx = Context::new();
        ctx.insert("LANG", "fr");
        let out = render(
            r#"{{ language_display_name(locale=LANG) }}"#,
            &ctx,
            make_translator(),
        );
        assert_eq!(out, "French");
    }

    #[test]
    fn language_native_name_in_template() {
        let mut ctx = Context::new();
        ctx.insert("LANG", "ja");
        let out = render(
            r#"{{ language_native_name(locale=LANG) }}"#,
            &ctx,
            make_translator(),
        );
        assert_eq!(out, "日本語");
    }

    #[test]
    fn language_picker_compose_with_direction_function() {
        // Realistic <option> render for an RTL+LTR picker.
        let mut ctx = Context::new();
        ctx.insert("code", "ar");
        let out = render(
            r#"<option value="{{ code }}" dir="{{ get_text_direction(locale=code) }}">{{ language_native_name(locale=code) }} — {{ language_display_name(locale=code) }}</option>"#,
            &ctx,
            make_translator(),
        );
        assert_eq!(
            out,
            r#"<option value="ar" dir="rtl">العربية — Arabic</option>"#
        );
    }

    #[test]
    fn rtl_helpers_default_to_ltr_when_locale_missing() {
        // No `locale=` arg → blank → not RTL (LTR is the safe default).
        let out = render(
            r#"{{ get_text_direction() }}|{{ is_rtl() }}"#,
            &Context::new(),
            make_translator(),
        );
        assert_eq!(out, "ltr|false");
    }

    #[test]
    fn translate_function_errors_without_key() {
        let mut tera = Tera::default();
        register(&mut tera, make_translator());
        tera.add_raw_template("t", r#"{{ translate(locale="en") }}"#)
            .unwrap();
        let err = tera.render("t", &Context::new()).unwrap_err();
        // Tera wraps the function error in a "Failed to render" outer.
        // Walk the source chain to find our message about `key`.
        let mut chain: Vec<String> = vec![format!("{err}")];
        let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&err);
        while let Some(e) = src {
            chain.push(format!("{e}"));
            src = e.source();
        }
        let joined = chain.join(" | ");
        assert!(
            joined.contains("key"),
            "expected error chain to mention `key`, got: {joined}"
        );
    }

    /// Each render asks the resolver, so one `Tera` serves every tenant's
    /// catalog: the function, the filter and the plural form alike.
    #[test]
    fn register_with_resolves_the_translator_per_render() {
        use std::sync::Mutex;
        let tenant = |word: &str| {
            let mut en = HashMap::new();
            en.insert("plain".to_owned(), word.to_owned());
            let mut plural = HashMap::new();
            plural.insert("other".to_owned(), format!("{word} {{count}}"));
            let mut plurals = HashMap::new();
            plurals.insert("n".to_owned(), plural);
            Arc::new(
                Translator::new(Locale::new("en"))
                    .add_locale(Locale::new("en"), en)
                    .add_plural_locale(Locale::new("en"), plurals),
            )
        };
        let current = Arc::new(Mutex::new(tenant("acme")));
        let mut tera = Tera::default();
        let pick = Arc::clone(&current);
        register_with(&mut tera, move || Arc::clone(&pick.lock().unwrap()));
        tera.add_raw_template(
            "t",
            r#"{{ translate(key="plain", locale="en") }}|{{ "plain" | translate(locale="en") }}|{{ translate_plural(key="n", n=2, locale="en", count=2) }}"#,
        )
        .unwrap();
        assert_eq!(
            tera.render("t", &Context::new()).unwrap(),
            "acme|acme|acme 2"
        );
        *current.lock().unwrap() = tenant("globex");
        assert_eq!(
            tera.render("t", &Context::new()).unwrap(),
            "globex|globex|globex 2"
        );
    }

    #[test]
    fn translate_plural_function_renders_per_locale() {
        // Polish three-form catalog, plus an English fallback via the source key.
        let mut pl_entry = HashMap::new();
        pl_entry.insert("one".to_owned(), "{count} strona".to_owned());
        pl_entry.insert("few".to_owned(), "{count} strony".to_owned());
        pl_entry.insert("many".to_owned(), "{count} stron".to_owned());
        let mut pl: HashMap<String, HashMap<String, String>> = HashMap::new();
        pl.insert("Pages: {count}".to_owned(), pl_entry);
        let t =
            Arc::new(Translator::new(Locale::new("en")).add_plural_locale(Locale::new("pl"), pl));

        let tmpl = r#"{{ translate_plural(key="Pages: {count}", n=num, locale=LANG, count=num) }}"#;
        let render_n = |lang: &str, num: i64| {
            let mut ctx = Context::new();
            ctx.insert("LANG", lang);
            ctx.insert("num", &num);
            render(tmpl, &ctx, Arc::clone(&t))
        };
        // Polish picks one/few/many by the CLDR rule.
        assert_eq!(render_n("pl", 1), "1 strona");
        assert_eq!(render_n("pl", 3), "3 strony");
        assert_eq!(render_n("pl", 5), "5 stron");
        // English has no plural entry → source key, {count} interpolated.
        assert_eq!(render_n("en", 2), "Pages: 2");
    }
}
