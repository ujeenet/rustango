//! Why a save was refused, in words for the person at the form, and the
//! input it is about. The main form and the inline rows share it.

use super::forms::FormError;
use super::render::{caption, escape};
use crate::core::{ArrayElem, FieldSchema, FieldType, ModelSchema, QueryError};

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

    /// Another row of `model` holds the key made of `columns`; with none
    /// known, the refusal names no field.
    pub(crate) fn taken(model: &'static ModelSchema, columns: &[&str]) -> Self {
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
        let message = format!("A {} with {which} already exists.", model.name);
        Self {
            inputs: fields
                .iter()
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
                    .map_or(" is not a valid value.", |f| bad_value(f, value));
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
        let (field, rest) = match e {
            QueryError::MaxLengthExceeded {
                field, max, actual, ..
            } => (
                field,
                format!(" is too long: {actual} characters, at most {max} are allowed."),
            ),
            QueryError::OutOfRange {
                field, min, max, ..
            } => (
                field,
                match (min, max) {
                    (Some(lo), Some(hi)) => format!(" must be between {lo} and {hi}."),
                    (Some(lo), None) => format!(" must be {lo} or more."),
                    (None, Some(hi)) => format!(" must be {hi} or less."),
                    (None, None) => " is out of range.".to_owned(),
                },
            ),
            QueryError::InvalidChoice { field, value, .. } => (
                field,
                format!(": value `{value}` is not one of the declared choices."),
            ),
            QueryError::ValidatorFailed { field, reason, .. } => (field, format!(": {reason}")),
            _ => return e.to_string().into(),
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

/// What is wrong with `value`, after the field's label.
fn bad_value(field: &FieldSchema, value: &str) -> &'static str {
    let out_of_range = || match value.starts_with('-') {
        true => " is too small.",
        false => " is too large.",
    };
    match field.ty {
        FieldType::I16 | FieldType::I32 | FieldType::I64 => {
            let digits = value.strip_prefix(['-', '+']).unwrap_or(value);
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                out_of_range()
            } else {
                " must be a whole number."
            }
        }
        FieldType::F32 | FieldType::F64 | FieldType::Decimal => {
            // "inf" and "nan" parse as floats but are no numbers here.
            if value.contains(|c: char| c.is_ascii_digit()) && value.parse::<f64>().is_ok() {
                out_of_range()
            } else {
                " must be a number."
            }
        }
        FieldType::Bool => " must be yes or no.",
        FieldType::Date => " must be a date.",
        FieldType::DateTime => " must be a date and time.",
        FieldType::Time => " must be a time.",
        FieldType::Uuid => " must be a UUID (32 letters a-f and digits).",
        FieldType::Json => " must be valid JSON.",
        FieldType::Binary => " must be hex digits, two for each byte.",
        FieldType::Array(ArrayElem::Text) => " must be a list, separated by commas.",
        FieldType::Array(_) => " must be whole numbers, separated by commas.",
        FieldType::HStore => " must be a JSON object of texts.",
        FieldType::Vector(_) => " must be a JSON list of numbers.",
        FieldType::Geometry(_) => " must be a JSON point with x and y.",
        _ => " is not a valid value.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(ty: FieldType, value: &str) -> &'static str {
        bad_value(&FieldSchema::new("n", "n", ty), value)
    }

    #[test]
    fn a_bad_number_says_what_is_wrong() {
        for v in ["many", "", "-", "3.5", " 5"] {
            assert_eq!(words(FieldType::I64, v), " must be a whole number.", "{v}");
        }
        assert_eq!(words(FieldType::I16, "40000"), " is too large.");
        assert_eq!(words(FieldType::I16, "-40000"), " is too small.");
        assert_eq!(words(FieldType::F64, "1e999"), " is too large.");
        assert_eq!(words(FieldType::F64, "inf"), " must be a number.");
        assert_eq!(words(FieldType::Decimal, "x1"), " must be a number.");
    }
}
