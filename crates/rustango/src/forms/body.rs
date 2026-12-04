//! A write body's members, typed as sent, and how each reads for a field.

use std::collections::HashMap;

use serde_json::Value;

use super::{json_number_text, parse_body_value, Encoding, FormError};
use crate::core::{FieldSchema, FieldType, SqlValue};

/// A write body's members by key: a form post is all [`BodyValue::Text`].
pub(crate) type BodyMap = HashMap<String, BodyValue>;

/// One write-body member as sent, so a JSON type is never read as text.
#[derive(Debug, Clone)]
pub(crate) enum BodyValue {
    /// A form post's value: blank on a nullable field is NULL.
    // Only the ViewSet form-post path builds it.
    #[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
    Text(String),
    /// JSON `null`.
    Null,
    /// A JSON string: `""` is a value, not NULL.
    Str(String),
    /// A JSON number as text; a Decimal's is the literal sent.
    Number(String),
    Bool(bool),
    /// A JSON array or object.
    Nested(Value),
}

impl BodyValue {
    /// The value for `field`; a JSON value of the wrong type is a parse error.
    pub(crate) fn read(&self, field: &FieldSchema) -> Result<SqlValue, FormError> {
        let parse = |raw: &str, encoding| parse_body_value(field, Some(raw), encoding);
        let numeric = matches!(
            field.ty,
            FieldType::I16
                | FieldType::I32
                | FieldType::I64
                | FieldType::F32
                | FieldType::F64
                | FieldType::Decimal
        );
        // Read from JSON text: a JSON array or object fits these.
        let structured = matches!(
            field.ty,
            FieldType::Json
                | FieldType::Array(_)
                | FieldType::Range(_)
                | FieldType::HStore
                | FieldType::Vector(_)
                | FieldType::Geometry(_)
        );
        match self {
            Self::Text(s) => parse(s, Encoding::Form),
            Self::Null if field.nullable => Ok(SqlValue::Null),
            Self::Str(s) if field.ty != FieldType::Json => parse(s, Encoding::Json),
            Self::Number(n) if numeric => parse(n, Encoding::Json),
            Self::Bool(b) if field.ty == FieldType::Bool => parse(&b.to_string(), Encoding::Json),
            Self::Nested(v) if structured => parse(&v.to_string(), Encoding::Json),
            Self::Null => Err(self.mismatch(field)),
            other if field.ty == FieldType::Json => {
                parse(&other.json().to_string(), Encoding::Json)
            }
            _ => Err(self.mismatch(field)),
        }
    }

    /// The JSON value sent; a form post's text as a string.
    pub(crate) fn json(&self) -> Value {
        match self {
            Self::Text(s) | Self::Str(s) => Value::String(s.clone()),
            Self::Null => Value::Null,
            Self::Number(n) => serde_json::from_str(n).unwrap_or(Value::Null),
            Self::Bool(b) => Value::Bool(*b),
            Self::Nested(v) => v.clone(),
        }
    }

    fn mismatch(&self, field: &FieldSchema) -> FormError {
        let kind = match self {
            Self::Null => "null",
            Self::Number(_) => "a number",
            Self::Bool(_) => "a bool",
            Self::Nested(Value::Array(_)) => "an array",
            Self::Nested(_) => "an object",
            Self::Text(_) | Self::Str(_) => "a string",
        };
        FormError::Parse {
            field: field.name.to_owned(),
            ty: field.ty.as_str(),
            value: self.json().to_string(),
            detail: format!("{kind} does not fit this field"),
        }
    }
}

impl BodyValue {
    /// A JSON member for `field` (`None`: no model field); `raw` is its text as sent.
    pub(crate) fn from_json(
        v: &Value,
        field: Option<&FieldSchema>,
        raw: Option<&serde_json::value::RawValue>,
    ) -> Self {
        match (v, field) {
            (Value::Null, _) => Self::Null,
            (Value::String(s), _) => Self::Str(s.clone()),
            (Value::Number(n), Some(f)) => Self::Number(json_number_text(f, n, raw)),
            (Value::Number(n), None) => Self::Number(n.to_string()),
            (Value::Bool(b), _) => Self::Bool(*b),
            (other, _) => Self::Nested(other.clone()),
        }
    }
}

/// `member` read for `field`; absent reads by the body's `encoding`.
pub(crate) fn read_member(
    field: &FieldSchema,
    member: Option<&BodyValue>,
    encoding: Encoding,
) -> Result<SqlValue, FormError> {
    match member {
        Some(v) => v.read(field),
        None => parse_body_value(field, None, encoding),
    }
}
