//! Custom template filters and functions.
//!
//! Register them once with the macros below and every Tera instance
//! the framework builds picks them up.
//!
//! Tera has no plugin API for block tags, so a custom
//! `{% mytag %}…{% endmytag %}` is not available. See
//! [`crate::cache::fragment`] for the same limit.
//!
//! ## Usage
//!
//! ```ignore
//! use std::collections::HashMap;
//! use serde_json::Value;
//!
//! fn shout(value: &Value, _args: &HashMap<String, Value>) -> crate::templates::extensions::Result<Value> {
//!     Ok(Value::String(
//!         value.as_str().unwrap_or("").to_uppercase() + "!"
//!     ))
//! }
//! rustango::register_template_filter!("shout", shout);
//!
//! fn build_version(_args: &HashMap<String, Value>) -> crate::templates::extensions::Result<Value> {
//!     Ok(Value::String(env!("CARGO_PKG_VERSION").to_string()))
//! }
//! rustango::register_template_function!("build_version", build_version);
//! ```
//!
//! Then in a template:
//!
//! ```jinja
//! {{ "hello" | shout }}      {# → HELLO! #}
//! {{ build_version() }}      {# → the running crate's version #}
//! ```
//!
//! ## Your own Tera instances
//!
//! [`html_tera`] and [`html_tera_from_glob`] already hold every
//! registered extension. Tera checks filter and function names when
//! templates load, so on a Tera you build yourself call
//! [`apply_to_tera`] before adding templates:
//!
//! ```ignore
//! let mut tera = rustango::templates::extensions::html_tera();
//! rustango::i18n::tera_tags::register(&mut tera, translator);
//! rustango::templates::extensions::load_glob(&mut tera, "templates/**/*")?;
//! ```
//!
//! Registrations must be plain `fn` pointers, not `Arc<dyn Fn>`,
//! because `inventory::submit!` stores them in a `static`. The macros
//! coerce your expression to the right pointer type for you.
//!
//! [`apply_to_tera`]: crate::templates::extensions::apply_to_tera

use std::collections::HashMap;

use serde_json::Value;
use tera::Tera;

/// Error a JSON-adapter filter or function returns. `?` works on
/// `serde_json::Error` and `String`, as `tera::Error` did on Tera 1.
#[derive(Debug)]
pub struct Error(String);

impl Error {
    /// An error with this message (Tera 1's `crate::templates::extensions::Error::msg`).
    pub fn msg(m: impl std::fmt::Display) -> Self {
        Self(m.to_string())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self(e.to_string())
    }
}

impl From<String> for Error {
    fn from(e: String) -> Self {
        Self(e)
    }
}

impl From<tera::Error> for Error {
    fn from(e: tera::Error) -> Self {
        Self(e.to_string())
    }
}

/// Result of a JSON-adapter filter or function.
pub type Result<T> = std::result::Result<T, Error>;

/// Signature of a filter on the JSON adapter (Tera 1's shape).
pub type TeraFilterFn = fn(&Value, &HashMap<String, Value>) -> Result<Value>;

/// Signature of a function on the JSON adapter (Tera 1's shape).
pub type TeraFunctionFn = fn(&HashMap<String, Value>) -> Result<Value>;

fn kwargs_to_json(kwargs: &tera::Kwargs) -> tera::TeraResult<HashMap<String, Value>> {
    kwargs
        .iter()
        .map(|(k, v)| {
            let v = serde_json::to_value(v).map_err(|e| tera::Error::message(e))?;
            Ok((k.to_string(), v))
        })
        .collect()
}

fn json_to_tera(v: &Value) -> tera::Value {
    tera::Value::from_serializable(v)
}

/// Wrap a Tera 1-shaped filter for Tera 2: one serde round trip each way per call.
/// Cost: ~36 ns per call over a native filter (release, short string; `benches/template_adapter.rs`).
pub fn adapt_filter<F>(
    f: F,
) -> impl Fn(&tera::Value, tera::Kwargs, &tera::State) -> tera::TeraResult<tera::Value>
       + Send
       + Sync
       + 'static
where
    F: Fn(&Value, &HashMap<String, Value>) -> Result<Value> + Send + Sync + 'static,
{
    move |v: &tera::Value, kwargs: tera::Kwargs, _: &tera::State| {
        // Tera 2 hands filters undefined values; refuse them as Tera 1 did.
        if v.is_undefined() {
            return Err(tera::Error::message("filter input is undefined"));
        }
        let input = serde_json::to_value(v).map_err(tera::Error::message)?;
        let args = kwargs_to_json(&kwargs)?;
        let out = f(&input, &args).map_err(tera::Error::message)?;
        Ok(json_to_tera(&out))
    }
}

/// Wrap a Tera 1-shaped function for Tera 2.
pub fn adapt_function<F>(
    f: F,
) -> impl Fn(tera::Kwargs, &tera::State) -> tera::TeraResult<tera::Value> + Send + Sync + 'static
where
    F: Fn(&HashMap<String, Value>) -> Result<Value> + Send + Sync + 'static,
{
    move |kwargs: tera::Kwargs, _: &tera::State| {
        let args = kwargs_to_json(&kwargs)?;
        let out = f(&args).map_err(tera::Error::message)?;
        Ok(json_to_tera(&out))
    }
}

/// One filter registration. Build it with
/// [`crate::register_template_filter!`].
pub struct TemplateFilter {
    /// Name templates use: `{{ value | foo }}`.
    pub name: &'static str,
    /// The callable.
    pub filter: TeraFilterFn,
}

inventory::collect!(TemplateFilter);

/// One function registration. Build it with
/// [`crate::register_template_function!`].
pub struct TemplateFunction {
    /// Name templates use: `{{ foo(arg=...) }}`.
    pub name: &'static str,
    /// The callable.
    pub function: TeraFunctionFn,
}

inventory::collect!(TemplateFunction);

/// Every name ends with `""`, so this escapes all templates, not just
/// Tera's default `.html`/`.htm`/`.xml` (#1721).
const ESCAPE_EVERY_TEMPLATE: &str = "";

/// A Tera that HTML-escapes every template, whatever its name, with
/// every framework filter and function that needs no runtime input and
/// every [`register_template_filter!`](crate::register_template_filter)
/// one already in. Use `{{ value | safe }}` for markup you trust.
///
/// Tera checks filter and function names when templates load, so
/// register anything else (`i18n::tera_tags::register`, an asset
/// manifest) on this Tera before [`load_glob`].
#[must_use]
pub fn html_tera() -> Tera {
    let mut tera = base_html_tera();
    register_framework(&mut tera);
    apply_to_tera(&mut tera);
    tera
}

/// Escape-everything Tera with only what the built-in templates use.
fn base_html_tera() -> Tera {
    let mut tera = Tera::default();
    tera.autoescape_on(vec![ESCAPE_EVERY_TEMPLATE]);
    register_json_encode(&mut tera);
    register_help_filter(&mut tera);
    tera
}

/// The framework's filters and functions that need no runtime input.
/// Ours replace Tera's built-ins of the same name (`pluralize`, `wordcount`).
#[allow(unused_variables)]
fn register_framework(tera: &mut Tera) {
    #[cfg(feature = "template_views")]
    {
        crate::templates::default_filters::register_filters(tera);
        crate::templates::humanize::register_filters(tera);
        crate::text::dateformat::register_filters(tera);
        crate::i18n::timezone::register_filters(tera);
        crate::text::lorem::register_functions(tera);
        crate::forms::csrf::register_csrf_filter(tera);
        crate::http::urls::register_url_tag(tera);
        crate::http::urls::register_querystring_filter(tera);
    }
}

/// Tera 1's built-in `json_encode`; Tera 2 dropped it.
fn register_json_encode(tera: &mut Tera) {
    tera.register_filter(
        "json_encode",
        |v: &tera::Value, _: tera::Kwargs, _: &tera::State| {
            serde_json::to_string(v).map_err(tera::Error::message)
        },
    );
}

/// Field help text as HTML: escaped, with each `` `…` `` span as `<code>`.
/// An unpaired backtick stays as text.
#[must_use]
pub fn help_html(text: &str) -> String {
    let parts: Vec<&str> = text.split('`').collect();
    let mut out = String::with_capacity(text.len() + 16);
    for (i, part) in parts.iter().enumerate() {
        let mut buf = Vec::with_capacity(part.len());
        tera::escape_html(part, &mut buf).expect("Vec write");
        let escaped = String::from_utf8(buf).expect("escaped utf-8");
        if i % 2 == 1 && i + 1 < parts.len() {
            out.push_str("<code>");
            out.push_str(&escaped);
            out.push_str("</code>");
        } else {
            if i % 2 == 1 {
                out.push('`');
            }
            out.push_str(&escaped);
        }
    }
    out
}

/// The built-in templates' Tera: escape-everything, `json_encode` and
/// `help_html`, then `templates` loaded. Names are checked at load, so
/// filters are registered first.
///
/// # Errors
/// The Tera error when a template does not parse or names an unknown filter.
pub(crate) fn builtin_html_tera<'a>(
    templates: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> tera::TeraResult<Tera> {
    let mut tera = base_html_tera();
    tera.add_raw_templates(templates)?;
    Ok(tera)
}

/// Register [`help_html`] as the `help_html` filter. Its output is not
/// marked safe; templates add `| safe`.
pub fn register_help_filter(tera: &mut Tera) {
    tera.register_filter("help_html", |v: &str, _: tera::Kwargs, _: &tera::State| {
        help_html(v)
    });
}

/// [`html_tera`] loaded from `glob`, e.g. `"templates/**/*"`, by [`load_glob`].
///
/// # Errors
/// As [`load_glob`].
pub fn html_tera_from_glob(glob: &str) -> tera::TeraResult<Tera> {
    let mut tera = html_tera();
    load_glob(&mut tera, glob)?;
    Ok(tera)
}

/// Load every file `glob` matches into `tera`, named by its path below
/// the glob's fixed part. A UTF-8 BOM (or UTF-16 BOM) is not rendered.
/// Register filters and functions first: Tera checks names at load.
///
/// # Errors
/// A bad glob, an unreadable file, every template that does not parse,
/// or every unknown filter, function, test or template name, each with
/// its template and line.
pub fn load_glob(tera: &mut Tera, glob: &str) -> tera::TeraResult<()> {
    let mut sources = Vec::new();
    for (path, name) in tera::load_from_glob(glob)? {
        let text = crate::text_file::read(&path).map_err(|e| {
            tera::Error::chain(format!("cannot read template {}", path.display()), e)
        })?;
        sources.push((name, text));
    }
    add_sources(tera, &sources)
}

/// Add `sources` in one batch. On failure, each one is parsed alone so
/// every syntax error is reported, not only the first.
fn add_sources(tera: &mut Tera, sources: &[(String, String)]) -> tera::TeraResult<()> {
    let Err(batch) = tera.add_raw_templates(sources.iter().map(|(n, s)| (n, s))) else {
        return Ok(());
    };
    let syntax: Vec<String> = sources
        .iter()
        .filter_map(
            |(name, src)| match Tera::default().add_raw_template(name, src) {
                Err(e) if matches!(e.kind(), tera::ErrorKind::SyntaxError(_)) => {
                    Some(e.to_string())
                }
                _ => None,
            },
        )
        .collect();
    if syntax.is_empty() {
        Err(batch)
    } else {
        Err(tera::Error::message(syntax.join("\n\n")))
    }
}

/// Add every registered filter and function to `tera`. Safe to call
/// twice, since a repeat registration just replaces the old one.
///
/// A registration that reuses a built-in name, such as `length` or
/// `upper`, replaces that built-in.
pub fn apply_to_tera(tera: &mut Tera) {
    for entry in inventory::iter::<TemplateFilter> {
        tera.register_filter(entry.name, adapt_filter(entry.filter));
    }
    for entry in inventory::iter::<TemplateFunction> {
        tera.register_function(entry.name, adapt_function(entry.function));
    }
}

/// Register a Tera filter. [`apply_to_tera`] installs it.
///
/// ```ignore
/// use std::collections::HashMap;
/// use serde_json::Value;
///
/// fn shout(v: &Value, _args: &HashMap<String, Value>) -> crate::templates::extensions::Result<Value> {
///     Ok(Value::String(v.as_str().unwrap_or("").to_uppercase()))
/// }
/// rustango::register_template_filter!("shout", shout);
/// ```
#[macro_export]
macro_rules! register_template_filter {
    ($name:expr, $filter:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::templates::extensions::TemplateFilter {
                name: $name,
                filter: {
                    const _FILTER: $crate::templates::extensions::TeraFilterFn = $filter;
                    _FILTER
                },
            }
        }
    };
}

/// Register a Tera function. [`apply_to_tera`] installs it.
///
/// ```ignore
/// use std::collections::HashMap;
/// use serde_json::Value;
///
/// fn version(_args: &HashMap<String, Value>) -> crate::templates::extensions::Result<Value> {
///     Ok(Value::String(env!("CARGO_PKG_VERSION").to_string()))
/// }
/// rustango::register_template_function!("version", version);
/// ```
#[macro_export]
macro_rules! register_template_function {
    ($name:expr, $function:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::templates::extensions::TemplateFunction {
                name: $name,
                function: {
                    const _FUNCTION: $crate::templates::extensions::TeraFunctionFn = $function;
                    _FUNCTION
                },
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A template an editor saved with a UTF-8 BOM renders without it.
    #[test]
    fn a_bom_in_a_template_file_is_not_rendered() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend(b"<p>{{ x }}</p>");
        std::fs::write(dir.path().join("page.html"), bytes).unwrap();
        let tera = html_tera_from_glob(&format!("{}/*.html", dir.path().display())).unwrap();
        let mut ctx = tera::Context::new();
        ctx.insert("x", "hi");
        assert_eq!(tera.render("page.html", &ctx).unwrap(), "<p>hi</p>");
    }

    /// The adapter never marks output safe: raw markup a JSON filter
    /// or function returns is escaped in an autoescaped template.
    #[test]
    fn adapted_filter_and_function_output_is_escaped() {
        fn raw(_: &Value, _: &HashMap<String, Value>) -> Result<Value> {
            Ok(Value::String("<script>x</script>".into()))
        }
        fn raw_fn(_: &HashMap<String, Value>) -> Result<Value> {
            Ok(Value::String("<script>y</script>".into()))
        }
        let mut tera = html_tera();
        tera.register_filter("raw", adapt_filter(raw));
        tera.register_function("raw_fn", adapt_function(raw_fn));
        tera.add_raw_template("t", "{{ 1 | raw }}{{ raw_fn() }}")
            .unwrap();
        let out = tera.render("t", &tera::Context::new()).unwrap();
        assert_eq!(
            out,
            "&lt;script&gt;x&lt;/script&gt;&lt;script&gt;y&lt;/script&gt;"
        );
    }

    /// An undefined input is an error, not an empty string: a typo in a
    /// variable name shows up.
    #[test]
    fn adapted_filter_refuses_an_undefined_value() {
        fn echo(v: &Value, _: &HashMap<String, Value>) -> Result<Value> {
            Ok(v.clone())
        }
        let mut tera = html_tera();
        tera.register_filter("echo", adapt_filter(echo));
        tera.add_raw_template("t", "{{ missing | echo }}").unwrap();
        let err = tera.render("t", &tera::Context::new()).unwrap_err();
        assert!(err.to_string().contains("undefined"), "{err}");
        tera.add_raw_template("n", "{{ none | echo }}").unwrap();
        let mut ctx = tera::Context::new();
        ctx.insert("none", &Value::Null);
        assert_eq!(tera.render("n", &ctx).unwrap(), "");
    }

    /// Tera's `preserve_order`: a struct loops in field order.
    #[test]
    fn a_struct_loops_in_field_order() {
        #[derive(serde::Serialize)]
        struct S {
            zeta: u8,
            alpha: u8,
        }
        let mut ctx = tera::Context::new();
        ctx.insert("s", &S { zeta: 1, alpha: 2 });
        let out = Tera::one_off("{% for k, v in s %}{{ k }}{% endfor %}", &ctx, false).unwrap();
        assert_eq!(out, "zetaalpha");
    }

    /// `json_encode` and `help_html` output is escaped unless `| safe`.
    #[test]
    fn native_filters_do_not_mark_output_safe() {
        let mut ctx = tera::Context::new();
        ctx.insert("x", "<script>`<b>`");
        let mut tera = html_tera();
        tera.add_raw_template("j", "{{ x | json_encode }}").unwrap();
        tera.add_raw_template("h", "{{ x | help_html }}").unwrap();
        assert_eq!(
            tera.render("j", &ctx).unwrap(),
            "&quot;&lt;script&gt;`&lt;b&gt;`&quot;"
        );
        assert_eq!(
            tera.render("h", &ctx).unwrap(),
            "&amp;lt;script&amp;gt;&lt;code&gt;&amp;lt;b&amp;gt;&lt;/code&gt;"
        );
    }

    /// Every built-in JSON filter, fed markup, renders it escaped.
    #[cfg(feature = "template_views")]
    #[test]
    fn no_default_filter_output_is_marked_safe() {
        let mut ctx = tera::Context::new();
        ctx.insert("x", "<script>alert(1)</script> https://e.com/<i>");
        let mut tera = html_tera();
        for &(name, _) in crate::templates::default_filters::FILTERS {
            tera.add_raw_template(name, &format!("{{{{ x | {name} }}}}"))
                .unwrap();
        }
        for &(name, _) in crate::templates::default_filters::FILTERS {
            let Ok(out) = tera.render(name, &ctx) else {
                continue;
            };
            assert!(
                !out.contains("<script") && !out.contains("<i>"),
                "{name}: {out}"
            );
        }
    }

    #[test]
    fn help_html_escapes_and_marks_code_spans() {
        assert_eq!(
            help_html("Use `a<b>` & `c`."),
            "Use <code>a&lt;b&gt;</code> &amp; <code>c</code>."
        );
        assert_eq!(help_html("one ` tick"), "one ` tick");
        assert_eq!(help_html("plain"), "plain");
    }

    #[test]
    fn apply_to_tera_is_a_noop_with_no_registrations() {
        // This test binary registers nothing, so the walk is empty.
        let mut tera = Tera::default();
        apply_to_tera(&mut tera);
        // A built-in filter still works.
        tera.add_raw_template("smoke.html", "{{ [1,2,3] | length }}")
            .unwrap();
        let rendered = tera
            .render("smoke.html", &tera::Context::new())
            .expect("built-in filter still works");
        assert_eq!(rendered, "3");
    }

    #[test]
    fn html_tera_escapes_templates_of_any_name() {
        let mut ctx = tera::Context::new();
        ctx.insert("x", "<script>");
        let mut tera = html_tera();
        for name in ["page", "a.tera", "a.j2", "a.html"] {
            tera.add_raw_template(name, "{{ x }}").unwrap();
            assert_eq!(tera.render(name, &ctx).unwrap(), "&lt;script&gt;", "{name}");
        }
        // Tera's own default leaves a `.tera` template raw (#1721).
        let mut bare = Tera::default();
        bare.add_raw_template("a.tera", "{{ x }}").unwrap();
        assert_eq!(bare.render("a.tera", &ctx).unwrap(), "<script>");
    }

    #[test]
    fn html_tera_from_glob_escapes_tera_files() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("p.tera"), "{{ x }}").unwrap();
        let tera = html_tera_from_glob(&format!("{}/**/*", dir.path().display())).unwrap();
        let mut ctx = tera::Context::new();
        ctx.insert("x", "<script>");
        assert_eq!(tera.render("p.tera", &ctx).unwrap(), "&lt;script&gt;");
    }

    #[test]
    fn apply_to_tera_is_idempotent_when_called_twice() {
        let mut tera = Tera::default();
        apply_to_tera(&mut tera);
        apply_to_tera(&mut tera);
        // Not panicking is the assertion.
    }

    /// The fn-pointer coercion works. `inventory::submit!` cannot go
    /// in a function body, so the real wiring is tested elsewhere.
    #[test]
    fn fn_pointer_coercion_smoke_test() {
        fn upper(
            v: &Value,
            _args: &HashMap<String, Value>,
        ) -> crate::templates::extensions::Result<Value> {
            Ok(Value::String(v.as_str().unwrap_or("").to_uppercase()))
        }
        let f: TeraFilterFn = upper;
        let mut tera = Tera::default();
        tera.register_filter(
            "upper_custom",
            crate::templates::extensions::adapt_filter(f),
        );
        tera.add_raw_template("t.html", r#"{{ "hi" | upper_custom }}"#)
            .unwrap();
        let r = tera.render("t.html", &tera::Context::new()).unwrap();
        assert_eq!(r, "HI");
    }
}
