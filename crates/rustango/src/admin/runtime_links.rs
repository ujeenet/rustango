//! A link to a runtime table the user may not view: the form shows it, says
//! why it is closed, and takes no value for it, whether or not a row has it.

use super::render;
use crate::forms;
use std::collections::HashMap;

use super::form_refusal::FormRefusal;
use crate::core::{FieldSchema, ModelSchema};

fn required(f: &FieldSchema) -> bool {
    !f.nullable && !forms::blank_takes_default(f, Some(""))
}

/// One line under the field.
pub(crate) fn note(f: &FieldSchema, edit: bool) -> &'static str {
    match (edit, required(f)) {
        (true, _) => {
            "This links to a table you may not see, so you cannot change it. It stays as it is."
        }
        (false, true) => {
            "This links to a table you may not see, and every row needs it. So you cannot add a \
             row here. Ask for the right to see that table."
        }
        (false, false) => "This links to a table you may not see, so you cannot choose a row here.",
    }
}

/// Why the new form of `model` cannot be saved by this user at all.
pub(crate) fn no_new_row(model: &'static ModelSchema, hidden: &[&str]) -> Option<FormRefusal> {
    let mut links = model.scalar_fields().filter(|f| hidden.contains(&f.name));
    links
        .find(|f| required(f))
        .map(|f| FormRefusal::from(format!("{}: {}", render::caption(f), note(f, false))))
}

/// The refusal of a posted value for one of the `hidden` links, given without
/// a look at the other table. `form` gets back what is stored, so the form
/// shown again can be saved. `stored` is the row as it is, on an edit.
pub(crate) fn settle(
    model: &'static ModelSchema,
    hidden: &[&str],
    form: &mut HashMap<String, String>,
    stored: Option<&serde_json::Value>,
) -> Option<FormRefusal> {
    let mut refusal = None;
    for f in model.scalar_fields().filter(|f| hidden.contains(&f.name)) {
        let now = match stored {
            Some(row) => render::render_value_for_input_json(row, f),
            None => forms::default_form_value(f).unwrap_or_default(),
        };
        let sent = form.insert(f.name.to_owned(), now.clone());
        if sent.is_some_and(|v| v.trim() != now) {
            let why = " links to a table you may not see, so you cannot change it.";
            refusal = Some(FormRefusal::about(f, why));
        }
    }
    match stored {
        None => no_new_row(model, hidden).or(refusal),
        Some(_) => refusal,
    }
}
