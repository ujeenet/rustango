//! Why a save was refused, in words for the person at the form, and the
//! input it is about. The main form and the inline rows share it.

use super::forms::FormError;
use super::render::{caption, escape};
use crate::core::{FieldSchema, ModelSchema, QueryError};
use crate::forms::words::{limit_words, value_words};

/// Shown above the refused form, and under the input it is about.
pub(crate) struct FormRefusal {
    pub(crate) message: String,
    /// The posted name of each input it is about, and the words shown under it.
    inputs: Vec<(String, String)>,
}

/// The inline row a refusal is about: as shown, and where it was posted.
#[derive(Clone)]
pub(crate) struct RowAt {
    pub(crate) row: String,
    pub(crate) prefix: String,
    pub(crate) slot: usize,
}

impl From<String> for FormRefusal {
    fn from(message: String) -> Self {
        Self {
            message,
            inputs: Vec::new(),
        }
    }
}

impl FormRefusal {
    /// `rest` follows the field's label: "Rating" + " is required.".
    pub(crate) fn about(field: &FieldSchema, rest: &str) -> Self {
        let message = format!("{}{rest}", caption(field));
        Self {
            inputs: vec![(field.name.to_owned(), message.clone())],
            message,
        }
    }

    /// Why no row may get the key `pk`: a browser drops `.` and `..` from a
    /// path, escaped or not, so its pages could never be opened.
    pub(crate) fn unreachable_key(field: &FieldSchema, pk: &str) -> Option<Self> {
        matches!(pk, "." | "..")
            .then(|| Self::about(field, " cannot be `.` or `..`: no page could show the row."))
    }

    /// Another row of `model`, called `label`, holds the key made of `columns`;
    /// with none known, the refusal names no field.
    pub(crate) fn taken(model: &'static ModelSchema, label: &str, columns: &[&str]) -> Self {
        let fields: Vec<&FieldSchema> = columns
            .iter()
            .filter_map(|c| model.field_by_column(c))
            .collect();
        let which = if fields.is_empty() {
            "these values".to_owned()
        } else {
            let labels: Vec<String> = fields.iter().map(|f| caption(f)).collect();
            format!("this {}", labels.join(" and "))
        };
        let message = format!("A {label} with {which} already exists.");
        Self::at(model, columns, message)
    }

    /// `message` at the fields of `columns`; one the model has not is left out.
    pub(crate) fn at(model: &'static ModelSchema, columns: &[&str], message: String) -> Self {
        let fields = columns.iter().filter_map(|c| model.field_by_column(c));
        Self {
            inputs: fields
                .map(|f| (f.name.to_owned(), message.clone()))
                .collect(),
            message,
        }
    }

    /// Says that the main form was not saved either.
    pub(crate) fn nothing_saved(mut self) -> Self {
        self.message = format!("Nothing was saved: {}", self.message);
        self
    }

    /// The error id of the log line, in the message above the form only.
    pub(crate) fn with_error_id(mut self, id: &str) -> Self {
        self.message = format!("{} (error id {id})", self.message);
        self
    }

    /// A value of `model` that could not be read from the form.
    pub(crate) fn of_value(model: &'static ModelSchema, e: &FormError) -> Self {
        let (name, rest) = match e {
            FormError::Missing { field } => (field, " is required."),
            FormError::Parse { field, value, .. } => {
                let rest = model
                    .field(field)
                    .map_or(" is not a valid value.", |f| value_words(f, value));
                (field, rest)
            }
            FormError::UnsupportedPk { field, .. } => (field, " cannot be used as a key here."),
            FormError::Seal { field, .. } => {
                // For the operator: the page does not say what is misconfigured.
                tracing::warn!(target: "rustango::admin", error = %e, "admin form value not sealed");
                (field, " could not be encrypted.")
            }
        };
        match model.field(name) {
            Some(f) => Self::about(f, rest),
            None => e.to_string().into(),
        }
    }

    /// A value outside its field's declared limits.
    pub(crate) fn of_limits(model: &'static ModelSchema, e: &QueryError) -> Self {
        let Some((field, rest)) = limit_words(e) else {
            return e.to_string().into();
        };
        match model.field(field) {
            Some(f) => Self::about(f, &rest),
            None => e.to_string().into(),
        }
    }

    /// This refusal in the inline row `at` of `model`.
    pub(crate) fn in_row(self, model: &str, at: &RowAt) -> Self {
        let RowAt { row, prefix, slot } = at;
        Self {
            message: format!("{model} row {row}: {}", self.message),
            inputs: self
                .inputs
                .into_iter()
                .map(|(name, text)| (format!("{prefix}-{slot}-{name}"), text))
                .collect(),
        }
    }

    /// `html`, marked invalid with the words under it when this refusal is
    /// about the input posted as `posted`; the page now calls it `name`.
    /// So is a typed secret: the page never sends it back, and an empty
    /// one would silently keep the stored value.
    pub(crate) fn mark(
        &self,
        html: String,
        posted: &str,
        name: &str,
        typed_secret: bool,
    ) -> String {
        let text = match self.inputs.iter().find(|(at, _)| at == posted) {
            Some((_, text)) => text.as_str(),
            None if typed_secret => "The new value was not saved. Type it again.",
            None => return html,
        };
        let name = escape(name);
        let attr = format!(r#"name="{name}""#);
        let marked = html.replacen(
            &attr,
            &format!(r#"{attr} aria-invalid="true" aria-describedby="{name}-error""#),
            1,
        );
        format!(
            r#"{marked}<p class="field-error" id="{name}-error">{}</p>"#,
            escape(text)
        )
    }
}
