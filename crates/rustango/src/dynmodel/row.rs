//! A runtime model's row, decoded strictly.

use serde_json::{Map, Value};

/// One row as `column -> JSON`. Credential columns are left out unless the
/// query asked for them.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub struct DynRow(Map<String, Value>);

impl DynRow {
    pub(crate) fn from_value(v: Value) -> Self {
        match v {
            Value::Object(map) => Self(map),
            other => unreachable!("a decoded row is an object, got {other}"),
        }
    }

    /// The column's value; `None` when the row does not carry it.
    #[must_use]
    pub fn get(&self, column: &str) -> Option<&Value> {
        self.0.get(column)
    }

    #[must_use]
    pub fn as_map(&self) -> &Map<String, Value> {
        &self.0
    }

    #[must_use]
    pub fn into_map(self) -> Map<String, Value> {
        self.0
    }
}

impl From<DynRow> for Value {
    fn from(row: DynRow) -> Self {
        Value::Object(row.0)
    }
}
