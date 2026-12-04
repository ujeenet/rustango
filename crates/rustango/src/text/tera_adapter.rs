//! The Tera 1-shaped JSON adapter: filters and functions written as
//! `fn(&Value, &HashMap<String, Value>) -> Result<Value>` run on Tera 2.
//! Public through `templates::extensions`; it lives here so lower layers
//! (text, i18n, urls) can register filters without naming `templates`.

use std::collections::HashMap;

use serde_json::Value;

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
