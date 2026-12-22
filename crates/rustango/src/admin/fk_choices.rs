//! FK fields on a form: a `<select>` of the target rows this user may link,
//! or the search input when the target has too many.

use std::collections::HashMap;

use axum::http::request::Parts;

use super::helpers::{
    admin_config_or_default, form_write, input_locked, is_secret_field, label_field, lookup_model,
    FormLayout,
};
use super::render;
use super::urls::AppState;
use crate::core::{AdminConfig, FieldSchema, ModelSchema, Relation};
use crate::http::url_codec::url_encode;

/// Most rows a select lists; a bigger target gets the search input.
const MAX_ROWS: usize = 100;

/// Most `<option>`s one inline panel spends on one field: past it, search.
const MAX_OPTIONS: usize = 10_000;

/// The option lists of one form, read once per target table.
/// Keyed by the target table and the column the FK stores.
#[derive(Default)]
pub(crate) struct FkChoices(HashMap<(&'static str, &'static str), Listed>);

enum Listed {
    /// Every row in reach, as `(stored value, label)`.
    All(Vec<(String, String)>),
    TooMany,
}

/// How a form edits one FK, when not as a plain input.
pub(crate) enum FkWidget<'a> {
    Select(&'a [(String, String)]),
    /// The autocomplete URL, ready for the typed text.
    Search(String),
}

impl FkChoices {
    /// The lists for `model`'s create form, or its edit form (`pk_locked`)
    /// with the inline panels. One read per target table.
    pub(crate) async fn for_form(
        state: &AppState,
        parts: &Parts,
        model: &'static ModelSchema,
        pk_locked: bool,
    ) -> Self {
        let locked = state.locked_fields(model, form_write(pk_locked));
        let mut fields: Vec<(&'static ModelSchema, &'static FieldSchema)> =
            FormLayout::of(model, &admin_config_or_default(model), pk_locked)
                .groups
                .into_iter()
                .flat_map(|(_, fields)| fields)
                .filter(|f| !input_locked(f, &locked, pk_locked))
                .map(|f| (model, f))
                .collect();
        if pk_locked {
            fields.extend(super::inlines::editable_fields(state, model));
        }

        let mut targets: Vec<(&'static ModelSchema, Vec<&'static FieldSchema>)> = Vec::new();
        for (owner, field) in fields {
            let Some((target, on)) = select_target(state, owner, field) else {
                continue;
            };
            match targets.iter_mut().find(|(t, _)| t.table == target.table) {
                Some((_, keys)) if keys.iter().any(|k| k.column == on.column) => {}
                Some((_, keys)) => keys.push(on),
                None => targets.push((target, vec![on])),
            }
        }

        let mut out = Self::default();
        for (target, keys) in targets {
            if let Err(e) = out.read(state, parts, target, &keys).await {
                // The plain input still works, so the form still opens.
                tracing::warn!(
                    target: "rustango::admin", error = %e, table = target.table,
                    "could not list the rows for a foreign key select"
                );
            }
        }
        out
    }

    async fn read(
        &mut self,
        state: &AppState,
        parts: &Parts,
        target: &'static ModelSchema,
        keys: &[&'static FieldSchema],
    ) -> Result<(), crate::sql::ExecError> {
        let Some(label) = label_field(target) else {
            return Ok(());
        };
        // A table marked too big to count is too big to list.
        let mut too_many = state.count_skipped_for_table(target.table);
        let mut rows = Vec::new();
        if !too_many {
            // One past the cap tells whether there are more, without a count.
            // In key order: by name the database would sort the whole table.
            let limit = i64::try_from(MAX_ROWS + 1).unwrap_or(i64::MAX);
            let shown = (keys, label);
            rows =
                super::views::fk_first_rows(state, parts, target, shown, Vec::new(), limit).await?;
            too_many = rows.len() > MAX_ROWS;
        }
        rows.retain(|row| {
            crate::auth::object_permissions::is_allowed(target.table, "view", parts, Some(row))
        });
        rows.sort_by(|a, b| by_label(a, b, label));
        for on in keys {
            let listed = if too_many {
                Listed::TooMany
            } else {
                Listed::All(options(&rows, on, label))
            };
            self.0.insert((target.table, on.column), listed);
        }
        Ok(())
    }

    /// How to edit `owner.field`, repeated in `inputs` rows of the page.
    pub(crate) fn widget(
        &self,
        admin_prefix: &str,
        owner: &'static ModelSchema,
        field: &FieldSchema,
        inputs: usize,
    ) -> Option<FkWidget<'_>> {
        let (Relation::Fk { to, on } | Relation::O2O { to, on }) = field.relation?;
        let search = || {
            FkWidget::Search(format!(
                "{admin_prefix}/{to}/__autocomplete?from={}&q=",
                url_encode(&format!("{}.{}", owner.table, field.name)),
            ))
        };
        let cfg = admin_config_or_default(owner);
        if cfg.autocomplete_fields.contains(&field.name) {
            return Some(search());
        }
        if has_own_widget(owner, &cfg, field) {
            return None;
        }
        Some(match self.0.get(&(to, on))? {
            Listed::All(o) if o.len().saturating_mul(inputs) <= MAX_OPTIONS => FkWidget::Select(o),
            Listed::All(_) | Listed::TooMany => search(),
        })
    }
}

/// Whether the model already says how to edit `field`. A generic FK's
/// content type has its own picker.
fn has_own_widget(owner: &ModelSchema, cfg: &AdminConfig, field: &FieldSchema) -> bool {
    field.choices.is_some()
        || owner
            .generic_relations
            .iter()
            .any(|g| g.ct_column == field.column)
        || is_secret_field(cfg, field)
        || cfg.raw_id_fields.contains(&field.name)
        || cfg
            .formfield_overrides
            .iter()
            .any(|(name, _)| *name == field.name)
}

/// The target and the column `field` stores, when its rows may be listed:
/// the user may view the target and the key is no secret.
fn select_target(
    state: &AppState,
    owner: &'static ModelSchema,
    field: &'static FieldSchema,
) -> Option<(&'static ModelSchema, &'static FieldSchema)> {
    let (Relation::Fk { to, on } | Relation::O2O { to, on }) = field.relation?;
    let cfg = admin_config_or_default(owner);
    if cfg.autocomplete_fields.contains(&field.name) || has_own_widget(owner, &cfg, field) {
        return None;
    }
    let target = lookup_model(state, to)?;
    let on = target.field_by_column(on)?;
    (!is_secret_field(&admin_config_or_default(target), on)).then_some((target, on))
}

/// Numbers by value, everything else as text without case.
fn by_label(
    a: &serde_json::Value,
    b: &serde_json::Value,
    label: &'static FieldSchema,
) -> std::cmp::Ordering {
    let number = |row: &serde_json::Value| row.get(label.name)?.as_f64();
    let text = |row| render::render_value_for_input_json(row, label).to_lowercase();
    match (number(a), number(b)) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        _ => text(a).cmp(&text(b)),
    }
}

/// `(stored value, label)` per row. A blank label shows the key, and rows
/// that share a label show it too, so the right one can be picked.
fn options(
    rows: &[serde_json::Value],
    on: &'static FieldSchema,
    label: &'static FieldSchema,
) -> Vec<(String, String)> {
    let pairs: Vec<(String, String)> = rows
        .iter()
        .map(|row| {
            (
                render::render_value_for_input_json(row, on),
                render::render_value_for_input_json(row, label),
            )
        })
        .filter(|(key, _)| !key.is_empty())
        .collect();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (_, text) in &pairs {
        *seen.entry(text).or_default() += 1;
    }
    pairs
        .iter()
        .map(|(key, text)| {
            let shown = if text.trim().is_empty() {
                key.clone()
            } else if seen[text.as_str()] > 1 {
                format!("{text} ({key})")
            } else {
                text.clone()
            };
            (key.clone(), shown)
        })
        .collect()
}
