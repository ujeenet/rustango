//! Why a save was refused, in words for the person at the form, and the
//! input it is about. The main form and the inline rows share it.

use super::forms::FormError;
use super::render::{caption, escape};
use crate::core::{ArrayElem, FieldSchema, FieldType, ModelSchema, QueryError};

/// Shown above the refused form, and under the input it is about.
pub(crate) struct FormRefusal {
    pub(crate) message: String,
    /// The posted name of the input, and the words shown under it.
    input: Option<(String, String)>,
}

impl From<String> for FormRefusal {
    fn from(message: String) -> Self {
        Self {
            message,
            input: None,
        }
    }
}

impl FormRefusal {
    /// `rest` follows the field's label: "Rating" + " is required.".
    pub(crate) fn about(field: &FieldSchema, rest: &str) -> Self {
        let message = format!("{}{rest}", caption(field));
        Self {
            input: Some((field.name.to_owned(), message.clone())),
            message,
        }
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

    /// This refusal in inline row `row` (as shown), posted as `slot` of `prefix`.
    pub(crate) fn in_row(self, model: &str, row: &str, (prefix, slot): (&str, usize)) -> Self {
        Self {
            message: format!("{model} row {row}: {}", self.message),
            input: self
                .input
                .map(|(name, text)| (format!("{prefix}-{slot}-{name}"), text)),
        }
    }

    /// `html`, marked invalid with the words under it when this refusal is
    /// about the input posted as `posted`; the page now calls it `name`.
    pub(crate) fn mark(&self, html: String, posted: &str, name: &str) -> String {
        let Some((_, text)) = self.input.as_ref().filter(|(at, _)| at == posted) else {
            return html;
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
