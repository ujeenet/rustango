//! The object a ViewSet puts around every success body.

use serde_json::{Map, Value};

/// A fixed object around each success body, for clients that expect one
/// shape everywhere. Set it with [`ViewSet::envelope`](super::ViewSet::envelope).
///
/// ```
/// use rustango::api::viewset::Envelope;
/// // {"data": <body>, "status": "success"}
/// let envelope = Envelope::new("data").field("status", "success");
/// ```
///
/// Values, not a closure: the OpenAPI document describes the same object.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Envelope {
    key: String,
    fields: Map<String, Value>,
}

impl Envelope {
    /// Put the body under `key`.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            fields: Map::new(),
        }
    }

    /// Add a constant next to the body. The same name again replaces it.
    ///
    /// # Panics
    /// If `name` is the body's own key.
    #[must_use]
    pub fn field(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        let name = name.into();
        assert!(
            name != self.key,
            "Envelope: `{name}` already holds the response body"
        );
        self.fields.insert(name, value.into());
        self
    }

    /// `body` inside the envelope.
    pub(super) fn wrap(&self, body: Value) -> Value {
        let mut out = self.fields.clone();
        out.insert(self.key.clone(), body);
        Value::Object(out)
    }

    /// The schema of [`Self::wrap`]: each constant is an `enum` of one value.
    #[cfg(feature = "openapi")]
    pub(super) fn schema(&self, body: crate::api::openapi::Schema) -> crate::api::openapi::Schema {
        use crate::api::openapi::Schema;
        let mut out = Schema::object().property(self.key.as_str(), body);
        for (name, value) in &self.fields {
            let type_ = match value {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(n) if n.is_f64() => "number",
                Value::Number(_) => "integer",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            let constant = Schema {
                type_: Some(type_.into()),
                enum_: vec![value.clone()],
                ..Schema::default()
            };
            out = out.property(name.as_str(), constant);
        }
        out.required(
            std::iter::once(&self.key)
                .chain(self.fields.keys())
                .cloned(),
        )
    }
}
