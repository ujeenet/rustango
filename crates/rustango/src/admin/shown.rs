//! What an edit form showed, posted back beside each input, so a save writes
//! only the fields the user changed. One place for the admin's own form, its
//! inline rows and the operator console's forms.

use super::render;
use crate::forms;
use std::collections::HashMap;

use super::helpers::{admin_config_or_default, always_posts, is_secret_field};
use crate::core::{FieldSchema, FieldType, ModelSchema, SqlValue};

/// The key of a field's mark in a posted row; no field name holds a `-`.
fn key(field: &FieldSchema) -> String {
    format!("shown-{}", field.name)
}

/// A digest of what a field's input shows: the same digest of the posted value
/// means the user did not touch it. Unsigned, because a forged one can only
/// leave out a field its sender may write.
fn digest(model: &'static ModelSchema, field: &FieldSchema, raw: Option<&str>) -> String {
    use sha2::{Digest as _, Sha256};
    let text = crate::forms::input_value::lf(raw.unwrap_or_default());
    let text = if field.ty == FieldType::String {
        // A textarea drops its first line break.
        let text = text.strip_prefix('\n').unwrap_or(&text);
        // A browser posts a colour in lower case.
        if always_posts(&admin_config_or_default(model), field) {
            text.to_ascii_lowercase()
        } else {
            text.to_owned()
        }
    } else {
        // A browser may spell the same value another way.
        forms::parse_form_value(field, raw).map_or(text, |v| format!("{v:?}"))
    };
    crate::hex::hex_encode(&Sha256::digest(text.as_bytes())[..16])
}

/// The hidden input beside `field`'s input, named under `prefix`; empty for a
/// secret, whose digest would let it be guessed. `again` is a refused save's
/// form and the prefix there: its own mark is kept, or none if it had none.
pub(crate) fn hidden_input(
    model: &'static ModelSchema,
    field: &FieldSchema,
    value: &str,
    prefix: &str,
    again: Option<(&HashMap<String, String>, &str)>,
) -> String {
    if is_secret_field(&admin_config_or_default(model), field) {
        return String::new();
    }
    let key = key(field);
    let mark = match again {
        Some((form, was)) => form.get(&format!("{was}{key}")).cloned(),
        None => Some(digest(model, field, Some(value))),
    };
    let escape = render::escape;
    mark.map_or_else(String::new, |mark| {
        format!(
            r#"<input type="hidden" name="{}{}" value="{}">"#,
            escape(prefix),
            escape(&key),
            escape(&mark),
        )
    })
}

/// Whether `form` holds the mark of any field of `model`; one without (a
/// script, a page from an older version) is written as it was sent.
pub(crate) fn marked(model: &ModelSchema, form: &HashMap<String, String>) -> bool {
    model.scalar_fields().any(|f| form.contains_key(&key(f)))
}

/// Whether the user left `field` as the form showed it.
pub(crate) fn untouched(
    model: &'static ModelSchema,
    field: &FieldSchema,
    form: &HashMap<String, String>,
) -> bool {
    form.get(&key(field))
        .is_some_and(|mark| *mark == digest(model, field, form.get(field.name).map(String::as_str)))
}

/// `true` when every submitted value equals the stored one, read the way the
/// edit form renders it. A typed secret is always a change: comparing it would
/// make the skip a guessing oracle.
pub(crate) fn unchanged(
    model: &'static ModelSchema,
    before: &serde_json::Value,
    values: &[(&'static str, SqlValue)],
) -> bool {
    let cfg = admin_config_or_default(model);
    values.iter().all(|(column, submitted)| {
        let Some(f) = model.scalar_fields().find(|f| f.column == *column) else {
            return false;
        };
        if is_secret_field(&cfg, f) {
            return false;
        }
        let stored = render::render_value_for_input_json(before, f);
        forms::parse_form_value(f, Some(&stored)).is_ok_and(|v| v == *submitted)
    })
}
