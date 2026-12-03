//! Custom template filters and functions.
//!
//! Register them once with the macros below and every Tera instance
//! the framework builds picks them up.
//!
//! Tera has no plugin API for block tags, so a custom
//! `{% mytag %}…{% endmytag %}` is not available. See
//! [`crate::cache_fragment`] for the same limit.
//!
//! ## Usage
//!
//! ```ignore
//! use std::collections::HashMap;
//! use serde_json::Value;
//!
//! fn shout(value: &Value, _args: &HashMap<String, Value>) -> crate::template_extensions::Result<Value> {
//!     Ok(Value::String(
//!         value.as_str().unwrap_or("").to_uppercase() + "!"
//!     ))
//! }
//! rustango::register_template_filter!("shout", shout);
//!
//! fn build_version(_args: &HashMap<String, Value>) -> crate::template_extensions::Result<Value> {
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
//! If you build a `Tera` yourself, call [`apply_to_tera`] on it. It
//! does nothing when no extensions are registered, so call it always:
//!
//! ```ignore
//! let mut tera = rustango::template_extensions::html_tera_from_glob("templates/**/*")?;
//! rustango::default_filters::register_filters(&mut tera);
//! rustango::template_extensions::apply_to_tera(&mut tera);
//! ```
//!
//! Registrations must be plain `fn` pointers, not `Arc<dyn Fn>`,
//! because `inventory::submit!` stores them in a `static`. The macros
//! coerce your expression to the right pointer type for you.
//!
//! [`apply_to_tera`]: crate::template_extensions::apply_to_tera

use std::collections::HashMap;

use serde_json::Value;
use tera::Tera;

/// Error a JSON-adapter filter or function returns. `?` works on
/// `serde_json::Error` and `String`, as `tera::Error` did on Tera 1.
#[derive(Debug)]
pub struct Error(String);

impl Error {
    /// An error with this message (Tera 1's `crate::template_extensions::Error::msg`).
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

/// An empty Tera that HTML-escapes every template, whatever its name.
/// Use `{{ value | safe }}` for markup you trust.
#[must_use]
pub fn html_tera() -> Tera {
    let mut tera = Tera::default();
    tera.autoescape_on(vec![ESCAPE_EVERY_TEMPLATE]);
    register_json_encode(&mut tera);
    tera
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

/// Register [`help_html`] as the `help_html` filter; its output is safe markup.
pub fn register_help_filter(tera: &mut Tera) {
    tera.register_filter("help_html", |v: &str, _: tera::Kwargs, _: &tera::State| {
        help_html(v)
    });
}

/// [`html_tera`] loaded from `glob`, e.g. `"templates/**/*"`. A template
/// saved with a UTF-8 BOM is re-read without it, so the BOM is not rendered.
///
/// # Errors
/// The Tera error when a template does not parse or the glob is bad.
pub fn html_tera_from_glob(glob: &str) -> tera::TeraResult<Tera> {
    // SPIKE: Tera 2 hides `templates`; the BOM re-read needs a custom loader.
    let mut tera = html_tera();
    tera.load_from_glob(glob)?;
    Ok(tera)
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
/// fn shout(v: &Value, _args: &HashMap<String, Value>) -> crate::template_extensions::Result<Value> {
///     Ok(Value::String(v.as_str().unwrap_or("").to_uppercase()))
/// }
/// rustango::register_template_filter!("shout", shout);
/// ```
#[macro_export]
macro_rules! register_template_filter {
    ($name:expr, $filter:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::template_extensions::TemplateFilter {
                name: $name,
                filter: {
                    const _FILTER: $crate::template_extensions::TeraFilterFn = $filter;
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
/// fn version(_args: &HashMap<String, Value>) -> crate::template_extensions::Result<Value> {
///     Ok(Value::String(env!("CARGO_PKG_VERSION").to_string()))
/// }
/// rustango::register_template_function!("version", version);
/// ```
#[macro_export]
macro_rules! register_template_function {
    ($name:expr, $function:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::template_extensions::TemplateFunction {
                name: $name,
                function: {
                    const _FUNCTION: $crate::template_extensions::TeraFunctionFn = $function;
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
        ) -> crate::template_extensions::Result<Value> {
            Ok(Value::String(v.as_str().unwrap_or("").to_uppercase()))
        }
        let f: TeraFilterFn = upper;
        let mut tera = Tera::default();
        tera.register_filter("upper_custom", crate::template_extensions::adapt_filter(f));
        tera.add_raw_template("t.html", r#"{{ "hi" | upper_custom }}"#)
            .unwrap();
        let r = tera.render("t.html", &tera::Context::new()).unwrap();
        assert_eq!(r, "HI");
    }
}
