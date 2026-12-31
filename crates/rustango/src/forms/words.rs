//! What is wrong with a value, in words for people. They follow the name of
//! the field: "Rating" + " must be a whole number.".

use crate::core::{ArrayElem, FieldSchema, FieldType, QueryError};

/// `value` could not be read as one of `field`.
pub(crate) fn value_words(field: &FieldSchema, value: &str) -> &'static str {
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
        FieldType::String if super::is_unreachable_key(value) => {
            " cannot be `.` or `..`: no page could show the row."
        }
        _ => " is not a valid value.",
    }
}

/// The field and the limit a value breaks; `None` for any other error.
pub(crate) fn limit_words(e: &QueryError) -> Option<(&str, String)> {
    Some(match e {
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
        _ => return None,
    })
}

/// Why `text` cannot be a value of `field`; `None` when it can.
#[cfg(feature = "_dynmodels")]
pub(crate) fn unfit(field: &FieldSchema, text: &str) -> Option<String> {
    let Ok(value) = super::parse_form_value(field, Some(text)) else {
        return Some(value_words(field, text).to_owned());
    };
    let e = crate::core::validate_value("", field, &value).err()?;
    Some(limit_words(&e).map_or(" is not a valid value.".to_owned(), |(_, words)| words))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(ty: FieldType, value: &str) -> &'static str {
        value_words(&FieldSchema::new("n", "n", ty), value)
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
