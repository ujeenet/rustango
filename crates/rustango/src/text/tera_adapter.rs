//! The Tera 1-shaped JSON adapter: filters and functions written as
//! `fn(&Value, &HashMap<String, Value>) -> Result<Value>` run on Tera 2.
//! Public through `templates::extensions`; it lives here so lower layers
//! (text, i18n, urls) can register filters without naming `templates`.

use std::collections::HashMap;

use serde_json::Value;
use tera::value::Key;

/// Error a JSON-adapter filter or function returns. `?` works on
/// `serde_json::Error` and `String`, as `tera::Error` did on Tera 1.
#[derive(Debug)]
pub struct Error(String);

impl Error {
    /// An error with this message (Tera 1's `tera::Error::msg`).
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

/// The same value as `tera::Value::from_serializable(v)`. The rows of a list
/// share their keys, which serde would copy for every row.
pub(crate) fn json_to_tera(v: &Value) -> tera::Value {
    to_tera(v, &mut Vec::new())
}

/// `keys` holds the keys of the object before `v` in the same list.
fn to_tera(v: &Value, keys: &mut Vec<Key<'static>>) -> tera::Value {
    match v {
        Value::Null => tera::Value::none(),
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => match (n.as_u64(), n.as_i64(), n.as_f64()) {
            (Some(n), ..) => n.into(),
            (_, Some(n), _) => n.into(),
            (.., Some(n)) => n.into(),
            _ => tera::Value::from_serializable(n),
        },
        Value::String(s) => s.as_str().into(),
        Value::Array(items) => {
            let mut keys = Vec::new();
            let items: Vec<_> = items.iter().map(|v| to_tera(v, &mut keys)).collect();
            items.into()
        }
        Value::Object(map) => {
            let mut out = tera::Map::with_capacity(map.len());
            for (at, (k, v)) in map.iter().enumerate() {
                if keys.get(at).and_then(Key::as_str) != Some(k) {
                    keys.truncate(at);
                    keys.push(k.clone().into());
                }
                out.insert(keys[at].clone(), json_to_tera(v));
            }
            out.into()
        }
    }
}

/// The context `Context::from_serialize(map)` gives.
#[cfg(feature = "admin")]
pub(crate) fn context_of(map: &serde_json::Map<String, Value>) -> tera::Context {
    let mut ctx = tera::Context::new();
    for (k, v) in map {
        ctx.insert_value(k.clone(), json_to_tera(v));
    }
    ctx
}

/// [`tera::escape_html`], byte for byte, writing the text between two escapes
/// at once and not one byte at a time.
pub(crate) fn escape_html(text: &str, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    let bytes = text.as_bytes();
    let mut done = 0;
    for (at, b) in bytes.iter().enumerate() {
        let escaped: &[u8] = match b {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'"' => b"&quot;",
            b'\'' => b"&#39;",
            _ => continue,
        };
        out.write_all(&bytes[done..at])?;
        out.write_all(escaped)?;
        done = at + 1;
    }
    out.write_all(&bytes[done..])
}

/// [`json_to_tera`] with a string marked safe; anything else stays escaped.
fn json_to_safe_tera(v: &Value) -> tera::Value {
    match v {
        Value::String(html) => tera::Value::safe_string(html),
        other => json_to_tera(other),
    }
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
    filter_with(f, json_to_tera)
}

/// [`adapt_filter`] whose string output is HTML: a template prints it
/// without `| safe`.
///
/// Only for HTML you built yourself, with every value in it escaped (see
/// [`html_escape`](crate::text::html_escape)). The input comes in unescaped, so
/// returning it as is lets a visitor run scripts in your page.
///
/// ```
/// use rustango::templates::extensions::adapt_filter_safe;
///
/// let mut tera = rustango::templates::tera::Tera::default();
/// tera.register_filter("bold", adapt_filter_safe(|v, _| {
///     let text = rustango::text::html_escape(v.as_str().unwrap_or(""));
///     Ok(format!("<b>{text}</b>").into())
/// }));
/// ```
pub fn adapt_filter_safe<F>(
    f: F,
) -> impl Fn(&tera::Value, tera::Kwargs, &tera::State) -> tera::TeraResult<tera::Value>
       + Send
       + Sync
       + 'static
where
    F: Fn(&Value, &HashMap<String, Value>) -> Result<Value> + Send + Sync + 'static,
{
    filter_with(f, json_to_safe_tera)
}

fn filter_with<F>(
    f: F,
    output: fn(&Value) -> tera::Value,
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
        Ok(output(&out))
    }
}

/// Wrap a Tera 1-shaped function for Tera 2.
pub fn adapt_function<F>(
    f: F,
) -> impl Fn(tera::Kwargs, &tera::State) -> tera::TeraResult<tera::Value> + Send + Sync + 'static
where
    F: Fn(&HashMap<String, Value>) -> Result<Value> + Send + Sync + 'static,
{
    function_with(f, json_to_tera)
}

/// [`adapt_function`] whose string output is HTML: a template prints it
/// without `| safe`. The warning on [`adapt_filter_safe`] holds here too:
/// escape every value you put in.
pub fn adapt_function_safe<F>(
    f: F,
) -> impl Fn(tera::Kwargs, &tera::State) -> tera::TeraResult<tera::Value> + Send + Sync + 'static
where
    F: Fn(&HashMap<String, Value>) -> Result<Value> + Send + Sync + 'static,
{
    function_with(f, json_to_safe_tera)
}

fn function_with<F>(
    f: F,
    output: fn(&Value) -> tera::Value,
) -> impl Fn(tera::Kwargs, &tera::State) -> tera::TeraResult<tera::Value> + Send + Sync + 'static
where
    F: Fn(&HashMap<String, Value>) -> Result<Value> + Send + Sync + 'static,
{
    move |kwargs: tera::Kwargs, _: &tera::State| {
        let args = kwargs_to_json(&kwargs)?;
        let out = f(&args).map_err(tera::Error::message)?;
        Ok(output(&out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_becomes_the_value_serde_gives() {
        let v = serde_json::json!({
            "rows": [
                {"id": 1, "name": "a", "tags": ["x", {"id": 2}, {"id": 3}]},
                {"id": -2, "name": null, "tags": []},
                {"name": "other order", "id": u64::MAX},
                {"id": 1.0, "name": "more", "tags": {"id": {"name": true}}, "extra": 1e300},
                {},
                "not an object",
                {"id": "a string longer than twenty-one bytes"},
            ],
            "": i64::MIN,
        });
        let ours = json_to_tera(&v);
        let serde = tera::Value::from_serializable(&v);
        assert_eq!(ours, serde);
        // `==` takes 1 for 1.0; the text also shows the kind and the key order.
        assert_eq!(format!("{ours:?}"), format!("{serde:?}"));
        #[cfg(feature = "admin")]
        assert_eq!(
            context_of(v.as_object().unwrap()),
            tera::Context::from_serialize(&v).unwrap()
        );
    }

    #[test]
    fn escape_html_writes_what_tera_writes() {
        for text in [
            "",
            "plain",
            "<",
            "&&",
            "<a href='x'>\"q\" & é日</a>",
            "end'",
        ] {
            let (mut ours, mut teras) = (Vec::new(), Vec::new());
            escape_html(text, &mut ours).unwrap();
            tera::escape_html(text, &mut teras).unwrap();
            assert_eq!(ours, teras, "{text}");
        }
    }

    fn render(template: &str) -> String {
        let mut tera = tera::Tera::default();
        let echo = |v: &Value, _: &HashMap<String, Value>| Ok(v.clone());
        tera.register_filter("plain", adapt_filter(echo));
        tera.register_filter("html", adapt_filter_safe(echo));
        let arg =
            |a: &HashMap<String, Value>| a.get("v").cloned().ok_or_else(|| Error::msg("needs `v`"));
        tera.register_function("plain", adapt_function(arg));
        tera.register_function("html", adapt_function_safe(arg));
        tera.autoescape_on(vec![""]);
        let mut ctx = tera::Context::new();
        ctx.insert("b", "<b>&</b>");
        ctx.insert("list", &["<i>"]);
        ctx.insert("none", &Value::Null);
        match tera
            .add_raw_template("t", template)
            .and_then(|()| tera.render("t", &ctx))
        {
            Ok(out) => out,
            Err(e) => format!("{e:?}"),
        }
    }

    /// Only the safe adapters skip the escaping; the plain ones keep it.
    #[test]
    fn only_the_safe_adapters_print_html() {
        assert_eq!(render("{{ b | html }}"), "<b>&</b>");
        assert_eq!(render("{{ html(v=b) }}"), "<b>&</b>");
        assert!(!render("{{ b | plain }}").contains("<b>"));
        assert!(!render("{{ plain(v=b) }}").contains("<b>"));
    }

    /// Only a string is HTML: text inside a list is still escaped.
    #[test]
    fn a_list_from_a_safe_adapter_stays_escaped() {
        assert!(!render("{{ list | html }}").contains("<i>"));
        assert!(!render("{% for x in html(v=list) %}{{ x }}{% endfor %}").contains("<i>"));
    }

    #[test]
    fn a_safe_adapter_handles_null_numbers_and_empty_text() {
        assert_eq!(render("{{ none | html }}"), "");
        assert_eq!(render("{{ 5 | html }}"), "5");
        assert_eq!(render("{{ html(v='') }}"), "");
    }

    /// The errors of the plain adapters: an undefined input, a missing argument.
    #[test]
    fn a_safe_adapter_reports_errors() {
        assert!(render("{{ html() }}").contains("needs `v`"));
        assert!(render("{{ nothing | html }}")
            .to_lowercase()
            .contains("undefined"));
    }
}
