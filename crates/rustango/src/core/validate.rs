//! Per-field write-time checks: `max_length`, `min`, `max`, `choices`,
//! decimal digits and the named validators.
//!
//! The query and SQL layers run these before binding a value. Type-shape
//! checks (`FieldType` vs `SqlValue`) live elsewhere.

use super::{FieldSchema, QueryError, SqlValue};
use crate::core::validators::{self as v, ValidationError};

/// Check one bound value against the rules declared on its field.
///
/// Skips `SqlValue::Null`, since the database enforces NOT NULL, and
/// `SqlValue::List`, whose elements are the caller's job.
///
/// # Errors
/// [`QueryError::MaxLengthExceeded`] for over-long strings,
/// [`QueryError::OutOfRange`] for integers outside `[min, max]`,
/// [`QueryError::InvalidChoice`] for a value outside `choices`, and
/// [`QueryError::UnknownValidator`] / [`QueryError::ValidatorFailed`]
/// from the named validators.
pub fn validate_value(
    model: &'static str,
    field: &FieldSchema,
    value: &SqlValue,
) -> Result<(), QueryError> {
    match value {
        SqlValue::String(s) => {
            check_max_length(model, field, s)?;
            // `blank` means "" is a valid value, whatever the rules for a non-empty one.
            if field.blank && s.is_empty() {
                return Ok(());
            }
            check_choices(model, field, s)?;
            check_named_validators(model, field, s)
        }
        SqlValue::I16(v) => check_int_range(model, field, i64::from(*v)),
        SqlValue::I32(v) => check_int_range(model, field, i64::from(*v)),
        SqlValue::I64(v) => check_int_range(model, field, *v),
        SqlValue::Decimal(d) => check_decimal(model, field, d),
        // No declared bounds apply to these variants.
        SqlValue::Null
        | SqlValue::List(_)
        | SqlValue::Array(_)
        | SqlValue::RangeLiteral(_)
        | SqlValue::F32(_)
        | SqlValue::F64(_)
        | SqlValue::Bool(_)
        | SqlValue::DateTime(_)
        | SqlValue::Date(_)
        | SqlValue::Time(_)
        | SqlValue::Uuid(_)
        | SqlValue::Json(_)
        | SqlValue::Binary(_)
        | SqlValue::HStore(_)
        | SqlValue::Vector(_)
        | SqlValue::Geometry { .. } => Ok(()),
    }
}

fn check_max_length(
    model: &'static str,
    field: &FieldSchema,
    value: &str,
) -> Result<(), QueryError> {
    let Some(max) = field.max_length else {
        return Ok(());
    };
    let actual = value.chars().count();
    let actual_u32 = u32::try_from(actual).unwrap_or(u32::MAX);
    if actual_u32 > max {
        return Err(QueryError::MaxLengthExceeded {
            model,
            field: field.name.to_owned(),
            max,
            actual: actual_u32,
        });
    }
    Ok(())
}

fn check_choices(model: &'static str, field: &FieldSchema, value: &str) -> Result<(), QueryError> {
    let Some(choices) = field.choices else {
        return Ok(());
    };
    if choices.iter().any(|(v, _)| *v == value) {
        return Ok(());
    }
    Err(QueryError::InvalidChoice {
        model,
        field: field.name.to_owned(),
        value: value.to_owned(),
        allowed: choices.iter().map(|(v, _)| *v).collect(),
    })
}

/// The one list of `#[rustango(validators = "...")]` names. It builds the
/// runtime dispatch and the `names` items the derive points at, so a name
/// the derive accepts always runs here.
macro_rules! named_validators {
    ($($name:ident => $check:path),* $(,)?) => {
        /// One item per accepted name; the derive refers to them, so a
        /// typo fails to compile.
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub mod names {
            $(pub const $name: &str = stringify!($name);)*
        }

        /// The accepted names.
        #[cfg(feature = "_dynmodels")]
        const NAMED: &[&str] = &[$(stringify!($name)),*];

        fn named_check(name: &str) -> Option<fn(&str) -> Result<(), ValidationError>> {
            match name {
                $(stringify!($name) => Some($check),)*
                _ => None,
            }
        }
    };
}

named_validators! {
    email => v::validate_email,
    url => v::validate_url,
    slug => v::validate_slug,
    unicode_slug => v::validate_unicode_slug,
    phone_e164 => v::validate_phone_e164,
    hex_color => v::validate_hex_color,
    uuid => v::validate_uuid,
    iso_date => v::validate_iso_date,
    iso_time => v::validate_iso_time,
    iso_datetime => v::validate_iso_datetime,
    ipv4 => v::validate_ipv4_address,
    ipv6 => v::validate_ipv6_address,
    // Either IP family; `genericipaddress` is an accepted alias.
    ip_address => v::validate_ip_address,
    genericipaddress => v::validate_ip_address,
    // Shape only: non-empty, no NUL, no `..` segments. It does not touch the disk.
    filepath => v::validate_filepath,
    filepath_field => v::validate_filepath,
    no_null => v::validate_prohibit_null_characters,
    email_list => v::validate_email_list,
    integer => v::validate_integer,
}

/// The check named `name`, for a field whose rules are known only at runtime:
/// its name to keep in [`FieldSchema::validators`], and why it refuses `text`.
/// `Err` lists the names there are.
#[cfg(feature = "_dynmodels")]
pub(crate) fn named_validator(
    name: &str,
    text: Option<&str>,
) -> Result<(&'static str, Option<String>), String> {
    let known = NAMED.iter().find(|n| **n == name).copied();
    let (Some(known), Some(check)) = (known, named_check(name)) else {
        return Err(NAMED.join(", "));
    };
    let refused = text.and_then(|t| check(t).err());
    Ok((known, refused.map(|e| e.to_string())))
}

/// Run each `#[rustango(validators = "...")]` name in
/// `field.validators` through the built-in `validators::*` family.
/// An unknown name gives [`QueryError::UnknownValidator`]; a rejected
/// value gives [`QueryError::ValidatorFailed`].
fn check_named_validators(
    model: &'static str,
    field: &FieldSchema,
    value: &str,
) -> Result<(), QueryError> {
    for name in field.validators {
        let Some(check) = named_check(name) else {
            return Err(QueryError::UnknownValidator {
                model,
                field: field.name.to_owned(),
                validator: name,
            });
        };
        if let Err(e) = check(value) {
            return Err(QueryError::ValidatorFailed {
                model,
                field: field.name.to_owned(),
                validator: name,
                reason: e.to_string(),
            });
        }
    }
    Ok(())
}

/// `NUMERIC(P, S)` bounds. Refused, not rounded: PG and MySQL round extra
/// fraction digits silently and SQLite keeps them, so only a refusal is the same everywhere.
fn check_decimal(
    model: &'static str,
    field: &FieldSchema,
    value: &rust_decimal::Decimal,
) -> Result<(), QueryError> {
    let Some(spec) = field.decimal else {
        return Ok(());
    };
    let (p, s) = (spec.max_digits() as usize, spec.decimal_places() as usize);
    v::validate_decimal(&value.to_string(), Some(p), Some(s)).map_err(|e| {
        QueryError::ValidatorFailed {
            model,
            field: field.name.to_owned(),
            validator: e.code,
            reason: e.message,
        }
    })
}

fn check_int_range(model: &'static str, field: &FieldSchema, value: i64) -> Result<(), QueryError> {
    let below = field.min.is_some_and(|m| value < m);
    let above = field.max.is_some_and(|m| value > m);
    if below || above {
        return Err(QueryError::OutOfRange {
            model,
            field: field.name.to_owned(),
            value,
            min: field.min,
            max: field.max,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{DecimalSpec, FieldType};

    fn price(spec: Option<DecimalSpec>) -> FieldSchema {
        let mut f = FieldSchema::new("amount", "amount", FieldType::Decimal);
        f.decimal = spec;
        f
    }

    fn check(f: &FieldSchema, text: &str) -> Result<(), &'static str> {
        let v = SqlValue::Decimal(text.parse().unwrap());
        validate_value("Price", f, &v).map_err(|e| match e {
            QueryError::ValidatorFailed { validator, .. } => validator,
            other => panic!("{other}"),
        })
    }

    #[test]
    fn a_sized_decimal_refuses_extra_digits() {
        let f = price(Some(DecimalSpec::new(5, 2)));
        assert_eq!(check(&f, "123.45"), Ok(()));
        assert_eq!(check(&f, "-123.4"), Ok(()));
        assert_eq!(check(&f, "1.2300"), Ok(()), "trailing zeros hold no digit");
        assert_eq!(check(&f, "1.234"), Err("max_decimal_places"));
        assert_eq!(check(&f, "1234.5"), Err("max_whole_digits"));
    }

    #[test]
    fn an_unsized_decimal_takes_any_value() {
        assert_eq!(check(&price(None), "123456789.123456789"), Ok(()));
    }
}
