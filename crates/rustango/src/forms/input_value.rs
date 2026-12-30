//! A stored value as its form input expects it, shared by the admin and template views.

use std::collections::HashMap;

use crate::core::{FieldSchema, FieldType, ModelSchema, SqlValue};

/// A bool cell: JSON `true`/`false`, or the `1`/`0` SQLite and MySQL
/// store when a row reaches JSON without the typed decode.
pub(crate) fn json_bool(v: &serde_json::Value) -> Option<bool> {
    v.as_bool().or_else(|| v.as_i64().map(|n| n != 0))
}

/// `field`'s value in `row` as its HTML input expects it: no offset on a
/// datetime, at most 3 fraction digits on a time, pretty JSON.
pub(crate) fn render_value_for_input_json(row: &serde_json::Value, field: &FieldSchema) -> String {
    let v = row.get(field.column).or_else(|| row.get(field.name));
    let Some(v) = v else { return String::new() };
    if v.is_null() {
        return String::new();
    }
    match field.ty {
        FieldType::I16 | FieldType::I32 | FieldType::I64 => v
            .as_i64()
            .map(|n| n.to_string())
            .unwrap_or_else(|| v.as_str().unwrap_or("").to_owned()),
        FieldType::F32 | FieldType::F64 => v
            .as_f64()
            .map(|n| n.to_string())
            .unwrap_or_else(|| v.as_str().unwrap_or("").to_owned()),
        FieldType::Bool => json_bool(v)
            .map(|b| b.to_string())
            .unwrap_or_else(|| v.as_str().unwrap_or("").to_owned()),
        FieldType::String | FieldType::Uuid => v.as_str().unwrap_or("").to_owned(),
        FieldType::Date => v.as_str().unwrap_or("").to_owned(),
        FieldType::Time => {
            // A time input clears a value with more than 3 fraction digits.
            let s = v.as_str().unwrap_or("");
            match chrono::NaiveTime::parse_from_str(s, "%H:%M:%S%.f") {
                Ok(t) if chrono::Timelike::nanosecond(&t) != 0 => {
                    t.format("%H:%M:%S%.3f").to_string()
                }
                _ => s.to_owned(),
            }
        }
        FieldType::DateTime => {
            // Truncate to `YYYY-MM-DDTHH:MM:SS` (no fractional / TZ)
            // for the datetime-local input. Accept both with-T and
            // with-space separators since serde_json may produce
            // either depending on the underlying chrono Format.
            let s = v.as_str().unwrap_or("");
            if s.len() >= 19 {
                s[..19].to_owned()
            } else {
                s.to_owned()
            }
        }
        FieldType::Json => {
            // A nullable field saves "" as NULL, so its `{}` must show.
            if !field.nullable && v == &serde_json::Value::Object(serde_json::Map::new()) {
                String::new()
            } else {
                serde_json::to_string_pretty(v).unwrap_or_default()
            }
        }
        // Decimal round-trips as a string via `row_to_json` to
        // preserve precision; Binary likewise (hex-encoded).
        FieldType::Decimal | FieldType::Binary => v.as_str().unwrap_or("").to_owned(),
        // PG array: the comma list the form parser splits.
        FieldType::Array(_) => v.as_array().map_or_else(
            || v.to_string(),
            |items| {
                items
                    .iter()
                    .map(|i| i.as_str().map_or_else(|| i.to_string(), str::to_owned))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        ),
        // PG range: literal string (or compact JSON fallback).
        FieldType::Range(_) => v.as_str().map_or_else(|| v.to_string(), str::to_owned),
        // PG hstore: compact JSON object form.
        FieldType::HStore => v.to_string(),
        // pgvector: compact JSON array form.
        FieldType::Vector(_) => v.to_string(),
        // PostGIS Point: compact JSON object form.
        FieldType::Geometry(_) => v.to_string(),
    }
}

/// `s` with every line break as LF.
pub(crate) fn lf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Text of a form as the user meant it; run before `form` is parsed.
///
/// A browser submits CRLF line breaks, and drops the first one of a textarea.
/// Text that differs from the stored one only so becomes the stored text;
/// any other text is saved with LF.
pub(crate) fn settle_text(
    model: &'static ModelSchema,
    form: &mut HashMap<String, String>,
    before: Option<&serde_json::Value>,
) {
    for f in model.scalar_fields().filter(|f| f.ty == FieldType::String) {
        let Some(sent) = form.get_mut(f.name) else {
            continue;
        };
        *sent = lf(sent);
        let Some(stored) = before.map(|row| render_value_for_input_json(row, f)) else {
            continue;
        };
        if echoes_text(sent, &stored) {
            *sent = stored;
        }
    }
}

/// Whether `sent` is `stored` as a textarea posts it back: other line breaks,
/// the first one dropped.
pub(crate) fn echoes_text(sent: &str, stored: &str) -> bool {
    let (sent, shown) = (lf(sent), lf(stored));
    sent == shown || shown.strip_prefix('\n') == Some(sent.as_str())
}

/// Whether `shown`, the prefill of `f`, may parse back to another value
/// than the stored one.
fn prefill_is_lossy(f: &FieldSchema, shown: &str) -> bool {
    use FieldType as T;
    match f.ty {
        // A time shows only milliseconds.
        T::DateTime
        | T::Time
        | T::Array(_)
        | T::Range(_)
        | T::HStore
        | T::Vector(_)
        | T::Geometry(_) => true,
        // `{}` and JSON null both show empty.
        T::Json => shown.is_empty(),
        // So do a nullable `""` and NULL; the form reads both back as NULL.
        T::String if f.nullable && shown.is_empty() => true,
        _ => f
            .choices
            .is_some_and(|c| !shown.is_empty() && !c.iter().any(|(v, _)| *v == shown)),
    }
}

/// Drop each lossy prefill (a time shown to the millisecond, say) that
/// `form` sent back as it was shown, so the stored value stays.
pub(crate) fn keep_echoed_lossy(
    model: &'static ModelSchema,
    form: &HashMap<String, String>,
    before: Option<&serde_json::Value>,
    values: &mut Vec<(&'static str, SqlValue)>,
) {
    for f in model.scalar_fields() {
        let submitted = form.get(f.name).map(String::as_str);
        let unchanged = before.zip(submitted).is_some_and(|(row, sent)| {
            let shown = render_value_for_input_json(row, f);
            if !prefill_is_lossy(f, &shown) {
                return false;
            }
            let sent = lf(sent);
            sent == shown
                // Browsers may drop a zero seconds part.
                || (matches!(f.ty, FieldType::DateTime | FieldType::Time)
                    && shown.strip_suffix(":00") == Some(sent.as_str()))
        });
        if unchanged {
            values.retain(|(c, _)| *c != f.column);
        }
    }
}
