//! HTML rendering helpers — handful of `format!` and per-`FieldType`
//! decoders. No template engine on purpose: keeps the dep tree small and
//! the output trivially auditable. We can swap in `maud` later if it
//! becomes worth it.

use serde_json::Value;
use std::fmt::Write as _;

use super::fk_choices::FkWidget;
use crate::core::{FieldSchema, FieldType};

/// Escape for HTML body or attribute context: the crate's one escaper.
pub(crate) use crate::text::html_escape as escape;

/// Parse a form-payload string into a typed [`serde_json::Value`]
/// matching `field.ty`. Used by the admin audit emit to coerce form
/// values back to typed JSON before diffing — operators see numbers
/// as numbers and booleans as booleans, not as quoted strings.
///
/// Falls back to `Value::String(raw)` when the raw doesn't parse as
/// the field's type (e.g. a malformed integer); the emit path's job
/// is to record what happened, not to validate.
pub(crate) fn coerce_form_to_json(field: &FieldSchema, raw: &str) -> Value {
    if raw.is_empty() && field.nullable {
        return Value::Null;
    }
    match field.ty {
        FieldType::I16 => raw
            .parse::<i16>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(raw.to_owned())),
        FieldType::I32 => raw
            .parse::<i32>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(raw.to_owned())),
        FieldType::I64 => raw
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(raw.to_owned())),
        FieldType::F32 => raw
            .parse::<f32>()
            .map(|n| crate::core::__json_value(&n))
            .unwrap_or_else(|_| Value::String(raw.to_owned())),
        FieldType::F64 => raw
            .parse::<f64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(raw.to_owned())),
        FieldType::Bool => match raw.to_ascii_lowercase().as_str() {
            "true" | "on" | "1" | "yes" => Value::Bool(true),
            "false" | "off" | "0" | "no" | "" => Value::Bool(false),
            _ => Value::String(raw.to_owned()),
        },
        // String / Uuid / Date / DateTime / Json all stringify cleanly.
        _ => Value::String(raw.to_owned()),
    }
}

pub(crate) use crate::forms::input_value::{json_bool, render_value_for_input_json};

/// An empty cell: a subtle dash the screen reader names.
pub(crate) const NULL_HTML: &str =
    r#"<span class="null" title="NULL">—<span class="sr-only">empty</span></span>"#;

/// A boolean cell: an icon plus the word for screen readers.
pub(crate) fn bool_html(value: bool) -> &'static str {
    if value {
        r##"<span class="rcms-bool yes" title="Yes"><svg class="icon" aria-hidden="true"><use href="#i-check-circle"/></svg><span class="sr-only">Yes</span></span>"##
    } else {
        r##"<span class="rcms-bool no" title="No"><svg class="icon" aria-hidden="true"><use href="#i-minus"/></svg><span class="sr-only">No</span></span>"##
    }
}

/// A column or field caption: the declared label, else the name in
/// sentence case (`launch_date` → "Launch date", `id` → "ID").
pub(crate) fn caption(field: &FieldSchema) -> String {
    match field.verbose_name {
        Some(label) => label.to_owned(),
        None => humanize(field.name),
    }
}

/// `snake_case` → "Snake case"; `id` and a trailing `_id` read "ID".
pub(crate) fn humanize(name: &str) -> String {
    let words: Vec<&str> = name.split('_').filter(|w| !w.is_empty()).collect();
    let mut out = String::with_capacity(name.len());
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if w.eq_ignore_ascii_case("id") {
            out.push_str("ID");
        } else if i == 0 {
            let mut chars = w.chars();
            if let Some(c) = chars.next() {
                out.extend(c.to_uppercase());
                out.push_str(chars.as_str());
            }
        } else {
            out.push_str(w);
        }
    }
    if out.is_empty() {
        name.to_owned()
    } else {
        out
    }
}

/// The badge tone for a choice value: a few common states get a colour,
/// the rest stay neutral.
fn choice_tone(value: &str) -> &'static str {
    match value.to_ascii_lowercase().as_str() {
        "active" | "published" | "done" | "complete" | "completed" | "approved" | "paid"
        | "open" | "enabled" | "live" | "success" => "b-success",
        "archived" | "pending" | "review" | "in_review" | "paused" | "on_hold" | "waiting"
        | "warning" => "b-warning",
        "failed" | "error" | "rejected" | "cancelled" | "canceled" | "blocked" | "disabled"
        | "deleted" => "b-error",
        _ => "b-neutral",
    }
}

/// A choice field's value as its label in a badge.
fn choice_html(field: &FieldSchema, raw: &str) -> Option<String> {
    let (value, label) = field.choices?.iter().find(|(v, _)| *v == raw)?;
    Some(format!(
        r#"<span class="badge {tone}" data-value="{value}">{label}</span>"#,
        tone = choice_tone(value),
        value = escape(value),
        label = escape(label),
    ))
}

/// Render a `<select>` widget over registered ContentType rows, for
/// the `ct_column` of a `#[rustango(generic_fk(...))]` declaration.
/// Replaces the raw `<input type="number">` an operator
/// would otherwise have to fill with a `rustango_content_types.id`
/// integer they'd have to memorize.
///
/// `value` is the currently-selected CT id as a string (numeric).
/// Empty string renders no row pre-selected. `readonly` true emits a
/// `disabled` attribute (matches the read-only feel `pk_locked` gives
/// the regular [`render_input`] path).
pub(crate) fn render_gfk_select(
    field: &FieldSchema,
    value: &str,
    readonly: bool,
    cts: &[crate::orm::contenttypes::ContentType],
) -> String {
    let name = escape(field.name);
    let disabled = if readonly { " disabled" } else { "" };
    let required = if field.nullable || field.primary_key {
        ""
    } else {
        " required"
    };
    let mut out = format!(r#"<select name="{name}" id="{name}"{required}{disabled}>"#,);
    out.push_str(r#"<option value="">— choose target —</option>"#);
    for ct in cts {
        let Some(id) = ct.id.get().copied() else {
            continue;
        };
        let selected = if value == id.to_string() {
            " selected"
        } else {
            ""
        };
        let label = escape(&format!("{}.{}", ct.app_label, ct.model_name));
        let _ = write!(out, r#"<option value="{id}"{selected}>{label}</option>"#);
    }
    out.push_str("</select>");
    out
}

/// Render a form input for `field`, optionally pre-filled with `value`.
/// PK fields get `readonly` when `pk_locked` is true (edit mode).
///
/// Delegates to [`render_input_with_widget`] with no widget override.
/// Call sites that have an [`AdminConfig`](crate::core::AdminConfig)
/// in scope should use [`render_input_with_widget`] directly and pass
/// the override so per-model `formfield_overrides` apply.
#[cfg(any(test, feature = "tenancy"))]
pub(crate) fn render_input(field: &FieldSchema, value: &str, pk_locked: bool) -> String {
    render_input_with_widget(field, value, pk_locked, None)
}

/// Same as [`render_input`] but consults an explicit widget override.
///
/// Backs per-model `formfield_overrides`. When `widget` is
/// `Some(name)` and matches a built-in widget identifier, the
/// emitted markup matches the override instead of the FieldType
/// default. Unknown names log a single tracing warning and fall
/// through to the default — typos shouldn't render an empty cell.
///
/// Built-in widget names + the FieldType(s) they apply to:
///
/// - `"password"` (String) — `<input type="password">`
/// - `"hidden"` (any) — `<input type="hidden">`
/// - `"textarea"` (String) — force `<textarea>`
/// - `"text"` (String) — force a one-line `<input type="text">`
/// - `"color"` (String) — `<input type="color">`
/// - `"range"` (I16/I32/I64) — `<input type="range">`
/// - `"email"` (String) — `<input type="email">`
/// - `"url"` (String) — `<input type="url">`
/// - `"tel"` (String) — `<input type="tel">`
/// - `"search"` (String) — `<input type="search">`
///
/// `"hidden"` is the only widget that applies regardless of
/// FieldType — useful for sealed inputs the operator shouldn't see
/// or edit. The others fall back to the FieldType default when
/// applied to an incompatible type (e.g. `"color"` on an integer)
/// so the override never produces a broken form.
pub(crate) fn render_input_with_widget(
    field: &FieldSchema,
    value: &str,
    pk_locked: bool,
    widget: Option<&str>,
) -> String {
    if let Some(name) = widget {
        if let Some(html) = render_named_widget(field, value, pk_locked, name) {
            return html;
        }
        tracing::warn!(
            target: "rustango::admin",
            field = %field.name,
            widget = %name,
            "unknown or incompatible formfield_overrides widget — falling back to FieldType default"
        );
    }
    render_input_default(field, value, pk_locked)
}

/// A `<select>` of `(value, label)` options for `field`; a stored value
/// outside them stays selected, so a save keeps it.
pub(crate) fn render_select<'o>(
    field: &FieldSchema,
    value: &str,
    pk_locked: bool,
    required: &str,
    options: impl Iterator<Item = (&'o str, &'o str)>,
) -> String {
    let name = escape(field.name);
    let val = escape(value);
    let disabled = if pk_locked { " disabled" } else { "" };
    let mut out = format!(r#"<select name="{name}" id="{name}"{required}{disabled}>"#);
    if field.nullable {
        out.push_str(r#"<option value=""></option>"#);
    }
    let mut seen = false;
    let mut body = String::new();
    for (v, label) in options {
        let selected = if value == v {
            seen = true;
            " selected"
        } else {
            ""
        };
        let _ = write!(
            body,
            r#"<option value="{}"{selected}>{}</option>"#,
            escape(v),
            escape(label)
        );
    }
    if !value.is_empty() && !seen {
        let _ = write!(out, r#"<option value="{val}" selected>{val}</option>"#);
    }
    out.push_str(&body);
    out.push_str("</select>");
    out
}

/// How a grant form takes its codename.
pub(crate) enum CodenameInput {
    /// Staff grants: one of these.
    #[cfg(feature = "admin-staff")]
    OneOf(std::collections::BTreeSet<String>),
    /// Tenant users' grants: any text, as an app may check codenames of its
    /// own; these are suggested.
    #[cfg(feature = "tenancy")]
    Suggest(std::collections::BTreeSet<String>),
}

/// The codename picker of a grant row.
#[cfg_attr(
    not(any(feature = "tenancy", feature = "admin-staff")),
    allow(unused_variables)
)]
pub(crate) fn render_codename_picker(
    field: &FieldSchema,
    value: &str,
    locked: bool,
    input: &CodenameInput,
) -> String {
    match *input {
        #[cfg(feature = "admin-staff")]
        CodenameInput::OneOf(ref known) => {
            let required = if locked { "" } else { " required" };
            let options = known.iter().map(|c| (c.as_str(), c.as_str()));
            render_select(field, value, locked, required, options)
        }
        #[cfg(feature = "tenancy")]
        CodenameInput::Suggest(ref known) => {
            let input = render_input(field, value, locked);
            if locked {
                return input;
            }
            let mut options = String::new();
            for c in known {
                let _ = write!(options, r#"<option value="{}"></option>"#, escape(c));
            }
            with_datalist(&input, field, field.name, "", &options)
        }
    }
}

/// `input` with a `<datalist>` of suggestions: `options` is its HTML and
/// `attrs` more attributes for the input. The page posts it as `id`.
fn with_datalist(input: &str, field: &FieldSchema, id: &str, attrs: &str, options: &str) -> String {
    let list = format!("{}_options", escape(id));
    let own = format!(r#"name="{}""#, escape(field.name));
    let wired = format!(r#"{own} list="{list}" autocomplete="off"{attrs}"#);
    let input = input.replacen(&own, &wired, 1);
    format!(r#"{input} <datalist id="{list}">{options}</datalist>"#)
}

/// An FK input: the `<select>` or search box `fk` asks for, else the
/// field's usual input. `id` is the `name` attribute the page posts.
pub(crate) fn render_fk_input(
    field: &FieldSchema,
    value: &str,
    locked: bool,
    widget: Option<&str>,
    id: &str,
    fk: Option<FkWidget<'_>>,
) -> String {
    match fk {
        None => render_input_with_widget(field, value, locked, widget),
        Some(FkWidget::Select(options)) => {
            let optional = field.nullable || field.blank;
            let required = if optional { "" } else { " required" };
            // With nothing picked yet, a blank option comes first: a
            // browser would send the first row.
            let field = FieldSchema {
                nullable: optional || value.is_empty(),
                ..*field
            };
            render_select(
                &field,
                value,
                locked,
                required,
                options
                    .iter()
                    .map(|(v, label)| (v.as_str(), label.as_str())),
            )
        }
        // `form.html` fills the `<datalist>` from the URL as you type.
        Some(FkWidget::Search(url)) => {
            // A name is typed here, so one line of text whatever the key's type.
            let typed = FieldSchema {
                ty: FieldType::String,
                ..*field
            };
            let widget = widget.filter(|w| *w == "hidden").unwrap_or("text");
            let input = render_input_with_widget(&typed, value, locked, Some(widget));
            let attrs = format!(r#" data-fk-search="{}""#, escape(&url));
            with_datalist(&input, field, id, &attrs, "")
        }
    }
}

/// Longest `max_length` a string field gets a one-line input for; a longer
/// or unlimited one gets a `<textarea>`.
const SINGLE_LINE_MAX: u32 = 255;

/// A `password`-widget input: always empty, `required` only when asked.
pub(crate) fn render_secret_input(field: &FieldSchema, locked: bool, required: bool) -> String {
    let name = escape(field.name);
    let required = if required && !locked && !field.nullable && !field.blank {
        " required"
    } else {
        ""
    };
    let readonly = if locked { " readonly" } else { "" };
    format!(
        r#"<input type="password" name="{name}" id="{name}" value="" autocomplete="new-password"{required}{readonly}>"#
    )
}

/// Default FieldType-derived widget — extracted so
/// [`render_input_with_widget`] can fall through to it after a
/// widget-override miss without duplicating the dispatch table.
fn render_input_default(field: &FieldSchema, value: &str, pk_locked: bool) -> String {
    let name = escape(field.name);
    let val = escape(value);
    // `blank = true` drops the `required` HTML attribute even on
    // NOT-NULL columns: an empty string is still a non-null value, so
    // the form may submit empty.
    // A locked input is never submitted-for, so it must not block submit.
    let required = if field.nullable
        || field.ty == FieldType::Bool
        || field.auto
        || field.primary_key
        || field.blank
        || pk_locked
    {
        ""
    } else {
        " required"
    };
    // Caller passes `pk_locked=true` to mean "render this field as
    // read-only" — used both for PKs on edit forms and for `readonly_fields` flagged via
    // `#[rustango(admin(...))]`.
    let readonly = if pk_locked { " readonly" } else { "" };

    // `#[rustango(choices = "...")]` renders as a `<select>` regardless of
    // FieldType. The option values are emitted as-is and the admin form
    // parser already accepts the string back through the field's column.
    if let Some(choices) = field.choices {
        return render_select(field, value, pk_locked, required, choices.iter().copied());
    }

    match field.ty {
        // A checkbox can't say NULL, so a nullable bool gets a tri-state select.
        FieldType::Bool if field.nullable => {
            let disabled = if pk_locked { " disabled" } else { "" };
            let mut out = format!(r#"<select name="{name}" id="{name}"{disabled}>"#);
            for (v, label) in [("", "Unknown"), ("true", "Yes"), ("false", "No")] {
                let selected = if value == v { " selected" } else { "" };
                let _ = write!(out, r#"<option value="{v}"{selected}>{label}</option>"#);
            }
            out.push_str("</select>");
            out
        }
        FieldType::Bool => {
            let checked = if value == "true" { " checked" } else { "" };
            format!(
                r#"<input type="checkbox" name="{name}" id="{name}" value="true"{checked}{readonly}>"#
            )
        }
        FieldType::I16 | FieldType::I32 | FieldType::I64 => {
            let mut attrs = String::new();
            if let Some(min) = field.min {
                let _ = write!(attrs, r#" min="{min}""#);
            }
            if let Some(max) = field.max {
                let _ = write!(attrs, r#" max="{max}""#);
            }
            format!(
                r#"<input type="number" step="1" name="{name}" id="{name}" value="{val}"{attrs}{required}{readonly}>"#
            )
        }
        FieldType::F32 | FieldType::F64 => {
            format!(
                r#"<input type="number" step="any" name="{name}" id="{name}" value="{val}"{required}{readonly}>"#
            )
        }
        FieldType::String => {
            let short = field.max_length.is_some_and(|n| n <= SINGLE_LINE_MAX);
            let widget = if short { "text" } else { "textarea" };
            render_named_widget(field, value, pk_locked, widget).unwrap_or_default()
        }
        FieldType::Date => format!(
            r#"<input type="date" name="{name}" id="{name}" value="{val}"{required}{readonly}>"#
        ),
        FieldType::DateTime => format!(
            r#"<input type="datetime-local" name="{name}" id="{name}" value="{val}"{required}{readonly}>"#
        ),
        FieldType::Time => {
            // A 1-second step makes a millisecond value invalid.
            let step = if value.contains('.') { "0.001" } else { "1" };
            format!(
                r#"<input type="time" name="{name}" id="{name}" value="{val}" step="{step}"{required}{readonly}>"#
            )
        }
        FieldType::Uuid => format!(
            r#"<input type="text" name="{name}" id="{name}" value="{val}" pattern="[0-9a-fA-F\-]+"{required}{readonly}>"#
        ),
        FieldType::Json => format!(
            r#"<textarea name="{name}" id="{name}"{readonly} class="mono">{val}</textarea>"#
        ),
        // `step="any"` on `type="number"` lets the browser accept any
        // number of decimal places. A tighter `step` could encode the
        // column scale; we omit it for now.
        FieldType::Decimal => format!(
            r#"<input type="number" step="any" inputmode="decimal" name="{name}" id="{name}" value="{val}"{required}{readonly}>"#
        ),
        // Binary inputs are typically uploads, but for admin
        // consistency we expose a hex text field; the form parser
        // accepts lowercase hex (even length).
        FieldType::Binary => format!(
            r#"<input type="text" name="{name}" id="{name}" value="{val}" pattern="[0-9a-f]*" inputmode="latin"{readonly} class="mono">"#
        ),
        // PG array: comma-separated text input (the form parser
        // splits on `,`). Placeholder hints the expected shape.
        // A line break inside an element needs more than one line.
        FieldType::Array(_) if value.contains(['\r', '\n']) => {
            format!(r#"<textarea name="{name}" id="{name}"{required}{readonly}>{val}</textarea>"#)
        }
        FieldType::Array(_) => format!(
            r#"<input type="text" name="{name}" id="{name}" value="{val}" placeholder="comma, separated, values"{required}{readonly}>"#
        ),
        // PG range: a range-literal text input (`[lower,upper)`).
        FieldType::Range(_) => format!(
            r#"<input type="text" name="{name}" id="{name}" value="{val}" placeholder="[lower,upper)"{required}{readonly}>"#
        ),
        // PG hstore: a JSON-object text input (`{{"k":"v"}}`).
        FieldType::HStore => format!(
            r#"<input type="text" name="{name}" id="{name}" value="{val}" placeholder="{{&quot;key&quot;: &quot;value&quot;}}"{required}{readonly}>"#
        ),
        // pgvector: a JSON-array text input (`[0.1, 0.2, ...]`).
        FieldType::Vector(_) => format!(
            r#"<input type="text" name="{name}" id="{name}" value="{val}" placeholder="[0.1, 0.2, ...]"{required}{readonly}>"#
        ),
        // PostGIS Point: a JSON-object text input (`{{"x":..,"y":..}}`).
        FieldType::Geometry(_) => format!(
            r#"<input type="text" name="{name}" id="{name}" value="{val}" placeholder="{{&quot;x&quot;: 0, &quot;y&quot;: 0, &quot;srid&quot;: 4326}}"{required}{readonly}>"#
        ),
    }
}

/// The widget that sends `value` back whole. A browser drops the line breaks
/// of a one-line input, and the outer spaces of an email or a URL.
fn lossless_widget<'w>(widget: &'w str, value: &str) -> &'w str {
    match widget {
        "text" | "email" | "url" | "tel" | "search" if value.contains(['\r', '\n']) => "textarea",
        "email" | "url" if value.trim_ascii() != value => "text",
        w => w,
    }
}

/// Render the named built-in widget override. Returns `None`
/// when the widget name is unknown OR is incompatible with the
/// field's [`FieldType`] (e.g. `"color"` applied to an integer),
/// signaling the caller to fall through to
/// [`render_input_default`].
///
/// `"hidden"` is the only widget that applies to every FieldType.
fn render_named_widget(
    field: &FieldSchema,
    value: &str,
    pk_locked: bool,
    widget: &str,
) -> Option<String> {
    let name = escape(field.name);
    let val = escape(value);
    // A locked input is never submitted-for, so it must not block submit.
    let required = if field.nullable
        || field.ty == FieldType::Bool
        || field.auto
        || field.primary_key
        || field.blank
        || pk_locked
    {
        ""
    } else {
        " required"
    };
    let readonly = if pk_locked { " readonly" } else { "" };

    match lossless_widget(widget, value) {
        // `"hidden"` is the universal override — any FieldType.
        "hidden" => Some(format!(
            r#"<input type="hidden" name="{name}" id="{name}" value="{val}">"#
        )),
        // String-typed widgets.
        // Never echoes the stored value.
        "password" if matches!(field.ty, FieldType::String) => {
            Some(render_secret_input(field, pk_locked, !required.is_empty()))
        }
        "textarea" if matches!(field.ty, FieldType::String) => {
            let maxlen = field
                .max_length
                .map(|n| format!(r#" maxlength="{n}""#))
                .unwrap_or_default();
            Some(format!(
                r#"<textarea name="{name}" id="{name}"{maxlen}{required}{readonly}>{val}</textarea>"#
            ))
        }
        // One line even when `max_length` would pick a `<textarea>`.
        "text" if matches!(field.ty, FieldType::String) => {
            let maxlen = field
                .max_length
                .map(|n| format!(r#" maxlength="{n}""#))
                .unwrap_or_default();
            Some(format!(
                r#"<input type="text" name="{name}" id="{name}" value="{val}"{maxlen}{required}{readonly}>"#
            ))
        }
        "color" if matches!(field.ty, FieldType::String) => Some(format!(
            r#"<input type="color" name="{name}" id="{name}" value="{val}"{required}{readonly}>{}"#,
            no_value_box(field, value, pk_locked)
        )),
        "email" if matches!(field.ty, FieldType::String) => Some(format!(
            r#"<input type="email" name="{name}" id="{name}" value="{val}"{required}{readonly}>"#
        )),
        "url" if matches!(field.ty, FieldType::String) => Some(format!(
            r#"<input type="url" name="{name}" id="{name}" value="{val}"{required}{readonly}>"#
        )),
        "tel" if matches!(field.ty, FieldType::String) => Some(format!(
            r#"<input type="tel" name="{name}" id="{name}" value="{val}"{required}{readonly}>"#
        )),
        "search" if matches!(field.ty, FieldType::String) => Some(format!(
            r#"<input type="search" name="{name}" id="{name}" value="{val}"{required}{readonly}>"#
        )),
        // Integer-typed widgets.
        "range" if matches!(field.ty, FieldType::I16 | FieldType::I32 | FieldType::I64) => {
            let mut attrs = String::new();
            if let Some(min) = field.min {
                attrs.push_str(&format!(r#" min="{min}""#));
            }
            if let Some(max) = field.max {
                attrs.push_str(&format!(r#" max="{max}""#));
            }
            Some(format!(
                r#"<input type="range" step="1" name="{name}" id="{name}" value="{val}"{attrs}{readonly}>{}"#,
                no_value_box(field, value, pk_locked)
            ))
        }
        // Unknown name or type mismatch → caller falls through to
        // the FieldType default. The warning is logged at the
        // dispatch site (`render_input_with_widget`).
        _ => None,
    }
}

/// The key of the "No value" box; no field name holds a `-`.
pub(crate) fn empty_key(field: &FieldSchema) -> String {
    format!("empty-{}", field.name)
}

/// The box beside a nullable input that cannot be empty itself, such as a
/// colour. Ticked, the field has no value, whatever the input posts.
fn no_value_box(field: &FieldSchema, value: &str, locked: bool) -> String {
    if locked || !field.nullable {
        return String::new();
    }
    let checked = if value.is_empty() { " checked" } else { "" };
    format!(
        r#" <label class="no-value"><input type="checkbox" name="{}" value="1" data-rustango-no-value{checked}> No value</label>"#,
        escape(&empty_key(field))
    )
}

/// The key of the "Keep" box; no field name holds a `-`.
pub(crate) fn keep_key(field: &FieldSchema) -> String {
    format!("keep-{}", field.name)
}

/// Whether the `color` or `range` input can show `value`. Another colour is
/// drawn as black or respelled, and a slider stops at its ends (0 and 100
/// where the field declares none).
fn widget_shows(widget: &str, field: &FieldSchema, value: &str) -> bool {
    match (widget, field.ty) {
        ("color", FieldType::String) => value
            .strip_prefix('#')
            .is_some_and(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())),
        ("range", FieldType::I16 | FieldType::I32 | FieldType::I64) => value
            .parse::<i64>()
            .is_ok_and(|n| (field.min.unwrap_or(0)..=field.max.unwrap_or(100)).contains(&n)),
        _ => true,
    }
}

/// The box beside an edit input that cannot show the stored `value`. Ticked,
/// the field stays as it is, whatever the input posts.
pub(crate) fn keep_box(field: &FieldSchema, value: &str, widget: Option<&str>) -> String {
    // An empty nullable field has its "No value" box.
    let shown = widget.is_none_or(|w| widget_shows(w, field, value));
    if shown || (value.is_empty() && field.nullable) {
        return String::new();
    }
    let label = match value {
        "" => "Keep it empty".to_owned(),
        v => format!("Keep <code>{}</code>", escape(v)),
    };
    format!(
        r#" <label class="no-value"><input type="checkbox" name="{}" value="1" data-rustango-no-value checked> {label}</label>"#,
        escape(&keep_key(field))
    )
}

// ============================================================== FK helpers

// ============================================================ Tri-dialect JSON companions
//
// The `_json` family below mirrors the PG-typed `render_value` /
// `read_joined_value_as_html` / `read_value_as_json` API surface,
// but takes a `&serde_json::Value` (the row object produced by
// `crate::sql::row_to_json` / `row_to_json_my` / `row_to_json_sqlite`)
// instead of a backend-specific `Row` type. The bundled admin's
// fetch path routes every row through
// `select_rows_as_json` → these renderers, so the rendering
// layer never sees a `PgRow` and works uniformly on PG / MySQL /
// SQLite.

/// Tri-dialect counterpart of [`render_value`]. Takes a JSON object
/// (`{ field.name: value }` per the [`crate::sql::row_to_json`]
/// shape) and renders the named field as HTML, applying the same
/// type-specific formatting:
///
/// * scalars → JSON numeric → `to_string`
/// * `Bool`  → [`bool_html`]: a check or minus icon plus the word
/// * a choice value → its label in a badge
/// * `String` / `Uuid` / `Date` → escaped text
/// * `DateTime` → `2026-01-31 14:05:09 UTC`
/// * `Json`  → compact JSON text
///
/// `null` (or missing key) renders as [`NULL_HTML`] — same as the
/// PG path's NULL marker. Decode errors aren't possible at this
/// layer (JSON is already typed); shape mismatches fall back to a
/// best-effort `to_string` of the underlying JSON node.
pub(crate) fn render_value_json(row: &Value, field: &FieldSchema) -> String {
    let v = row.get(field.name);
    if matches!(v, None | Some(Value::Null)) {
        // Bool keeps its icon shape even for NULL — admin
        // list rows scan cleaner as a vertical line of icons than
        // text/NULL mixed.
        return if field.ty == FieldType::Bool {
            bool_html(false).to_owned()
        } else {
            NULL_HTML.to_owned()
        };
    }
    let v = v.unwrap();
    if let Some(badge) = v.as_str().and_then(|raw| choice_html(field, raw)) {
        return badge;
    }
    match field.ty {
        FieldType::Bool => bool_html(json_bool(v) == Some(true)).to_owned(),
        // A number's text has nothing to escape.
        FieldType::I16 | FieldType::I32 | FieldType::I64 => v
            .as_i64()
            .map_or_else(|| escape(&v.to_string()), |n| n.to_string()),
        FieldType::F32 | FieldType::F64 => v
            .as_f64()
            .map_or_else(|| escape(&v.to_string()), |n| n.to_string()),
        FieldType::String
        | FieldType::Uuid
        | FieldType::Date
        | FieldType::Time
        | FieldType::Decimal => escape(v.as_str().unwrap_or("")),
        FieldType::DateTime => {
            let raw = v.as_str().unwrap_or("");
            chrono::DateTime::parse_from_rfc3339(raw).map_or_else(
                |_| escape(raw),
                |at| {
                    at.with_timezone(&chrono::Utc)
                        .format("%Y-%m-%d %H:%M:%S UTC")
                        .to_string()
                },
            )
        }
        FieldType::Binary => {
            // Hex-encoded by `row_to_json*`; render the head + a
            // truncation marker so list cells stay readable.
            let s = v.as_str().unwrap_or("");
            if s.len() > 16 {
                escape(&format!("{}… ({} hex chars)", &s[..16], s.len()))
            } else {
                escape(s)
            }
        }
        // Compact; the span may break anywhere, so a long value wraps in
        // its cell instead of widening the table (other cells keep their words).
        FieldType::Json => serde_json::to_string(v)
            .map(|s| format!(r#"<span class="cell-json">{}</span>"#, escape(&s)))
            .unwrap_or_default(),
        // PG array: compact JSON form in the list cell.
        FieldType::Array(_) => serde_json::to_string(v)
            .map(|s| escape(&s))
            .unwrap_or_default(),
        // PG range: literal string in the list cell.
        FieldType::Range(_) => escape(v.as_str().unwrap_or("")),
        // PG hstore: compact JSON object in the list cell.
        FieldType::HStore => serde_json::to_string(v)
            .map(|s| escape(&s))
            .unwrap_or_default(),
        // pgvector: compact JSON array in the list cell.
        FieldType::Vector(_) => serde_json::to_string(v)
            .map(|s| escape(&s))
            .unwrap_or_default(),
        // PostGIS Point: compact JSON object in the list cell.
        FieldType::Geometry(_) => serde_json::to_string(v)
            .map(|s| escape(&s))
            .unwrap_or_default(),
    }
}

/// Read a value as a string (map key or URL fragment). JSON-shape
/// version: read the value at `field.name` and return its string
/// form, or `None` for `NULL` / missing / unsupported types.
pub(crate) fn read_value_as_string_json(row: &Value, field: &FieldSchema) -> Option<String> {
    read_value_as_string_at_json(row, field, field.name)
}

/// Tri-dialect counterpart of [`read_value_as_string_at`]. The
/// `key` parameter is the JSON-map lookup name (typically
/// `field.name` for direct cells, or a facet alias like
/// `"facet_value"` for SELECT-AS aliases). PG-typed counterpart's
/// behavior is preserved: `Bool` / `F32` / `F64` / `Date` /
/// `DateTime` / `Json` are NOT supported as PK/FK key shapes and
/// return `None`.
pub(crate) fn read_value_as_string_at_json(
    row: &Value,
    field: &FieldSchema,
    key: &str,
) -> Option<String> {
    let v = row.get(key)?;
    if v.is_null() {
        return None;
    }
    match field.ty {
        FieldType::I16 | FieldType::I32 | FieldType::I64 => v.as_i64().map(|n| n.to_string()),
        FieldType::String | FieldType::Uuid => v.as_str().map(str::to_owned),
        _ => None,
    }
}

/// Tri-dialect counterpart of [`read_joined_value_as_html`]. Reads
/// from `<alias>__<field.column>` in the JSON row object — the
/// admin fetch path writes joined columns under that prefixed key
/// so the JSON shape stays self-describing. Returns
/// already-HTML-escaped text or `None` for `NULL` (LEFT JOIN miss)
/// and unsupported types (`FieldType::Json`).
pub(crate) fn read_joined_value_as_html_json(
    row: &Value,
    alias: &str,
    field: &FieldSchema,
) -> Option<String> {
    let key = format!("{}__{}", alias, field.column);
    let v = row.get(&key)?;
    if v.is_null() {
        return None;
    }
    name_text(v, field).map(|s| escape(&s))
}

/// The value of a `display` field as the name of its row; `None` for a NULL
/// and for the types no name can be made of.
pub(crate) fn name_text(v: &Value, field: &FieldSchema) -> Option<String> {
    match field.ty {
        FieldType::I16 | FieldType::I32 | FieldType::I64 => v.as_i64().map(|n| n.to_string()),
        FieldType::F32 | FieldType::F64 => v.as_f64().map(|n| n.to_string()),
        FieldType::Bool => json_bool(v).map(|b| b.to_string()),
        FieldType::String
        | FieldType::Uuid
        | FieldType::Date
        | FieldType::Time
        | FieldType::DateTime
        | FieldType::Decimal => v.as_str().map(str::to_owned),
        FieldType::Binary => v.as_str().map(|s| {
            if s.len() > 16 {
                format!("{}… ({} hex chars)", &s[..16], s.len())
            } else {
                s.to_owned()
            }
        }),
        FieldType::Json
        | FieldType::Array(_)
        | FieldType::Range(_)
        | FieldType::HStore
        | FieldType::Vector(_)
        | FieldType::Geometry(_) => None,
    }
}

/// Tri-dialect counterpart of [`read_value_as_json`]. Walks the
/// already-decoded JSON row object and re-extracts the named field
/// as a `serde_json::Value` shaped consistently with what
/// `serde_json::to_value(&model.field)` would produce. Mostly an
/// identity passthrough since the row is already JSON; provides the
/// same coercion fallbacks as the PG path (e.g. strings parsing as
/// numbers when the field type is `I64`).
pub(crate) fn read_value_as_json_from_json(row: &Value, field: &FieldSchema) -> Value {
    let v = row.get(field.name).cloned().unwrap_or(Value::Null);
    if v.is_null() {
        return Value::Null;
    }
    // Coerce the existing JSON value to the field's expected JSON
    // shape. Most types pass through unchanged; the exceptions
    // (`String → I64` when the row stores numbers as strings, e.g.
    // SQLite TEXT-affinity dates) get coerced.
    match field.ty {
        FieldType::I16 | FieldType::I32 | FieldType::I64 => {
            v.as_i64().map(Value::from).unwrap_or(v)
        }
        FieldType::F32 | FieldType::F64 => v.as_f64().map(Value::from).unwrap_or(v),
        FieldType::Bool => json_bool(&v).map(Value::from).unwrap_or(v),
        _ => v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{FieldSchema, FieldType};
    use serde_json::json;

    fn field(name: &'static str, column: &'static str, ty: FieldType) -> FieldSchema {
        FieldSchema {
            name,
            column,
            ty,
            nullable: true,
            primary_key: false,
            auto: false,
            auto_now: false,
            unique: false,
            max_length: None,
            min: None,
            max: None,
            default: None,
            relation: None,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }
    }

    /// The derive accepts these names, so each must draw something.
    #[test]
    fn every_widget_name_renders() {
        for widget in crate::core::WIDGETS {
            let drawn = [FieldType::String, FieldType::I64]
                .map(|ty| render_named_widget(&field("f", "f", ty), "", false, widget).is_some());
            assert!(drawn.contains(&true), "{widget}");
        }
    }

    /// Browsers clear a time input with more than 3 fraction digits.
    #[test]
    fn time_prefill_fits_a_time_input() {
        let f = field("at", "at", FieldType::Time);
        for (stored, shown) in [
            ("10:00:00.123456", "10:00:00.123"),
            ("10:00:00.1", "10:00:00.100"),
            ("10:00:05", "10:00:05"),
        ] {
            assert_eq!(
                render_value_for_input_json(&json!({ "at": stored }), &f),
                shown
            );
        }
        // A step of 1 second would make a millisecond value invalid.
        assert!(render_input(&f, "10:00:00.123", false).contains(r#"step="0.001""#));
        assert!(render_input(&f, "10:00:05", false).contains(r#"step="1""#));
    }

    #[test]
    fn coerced_f32_keeps_its_digits() {
        let f = field("ratio", "ratio", FieldType::F32);
        assert_eq!(coerce_form_to_json(&f, "0.1"), json!(0.1));
    }

    #[test]
    fn render_value_json_bool_uses_an_icon_and_a_word() {
        let f = field("active", "active", FieldType::Bool);
        let row = json!({ "active": true });
        let html = render_value_json(&row, &f);
        assert!(html.contains("rcms-bool yes"));
        assert!(
            html.contains("#i-check-circle") && html.contains(">Yes<"),
            "{html}"
        );
        let row = json!({ "active": false });
        let html = render_value_json(&row, &f);
        assert!(html.contains("rcms-bool no"));
        assert!(html.contains("#i-minus") && html.contains(">No<"), "{html}");
    }

    #[test]
    fn a_choice_renders_its_label_in_a_badge() {
        let mut f = field("status", "status", FieldType::String);
        f.choices = Some(&[("active", "Active"), ("draft", "Draft <x>")]);
        let html = render_value_json(&json!({ "status": "active" }), &f);
        assert_eq!(
            html,
            r#"<span class="badge b-success" data-value="active">Active</span>"#
        );
        let html = render_value_json(&json!({ "status": "draft" }), &f);
        assert!(
            html.contains("b-neutral") && html.contains("Draft &lt;x&gt;"),
            "{html}"
        );
        // A value outside the choices stays plain text.
        assert_eq!(render_value_json(&json!({ "status": "gone" }), &f), "gone");
    }

    #[test]
    fn humanize_reads_like_a_label() {
        assert_eq!(humanize("launch_date"), "Launch date");
        assert_eq!(humanize("id"), "ID");
        assert_eq!(humanize("category_id"), "Category ID");
        assert_eq!(humanize("title"), "Title");
    }

    #[test]
    fn render_value_json_null_renders_em_null_except_for_bool() {
        let f_str = field("name", "name", FieldType::String);
        let row = json!({ "name": null });
        assert_eq!(render_value_json(&row, &f_str), NULL_HTML);
        // Bool NULL still renders as the "no" icon so list cells
        // stay a clean vertical line of icons.
        let f_bool = field("active", "active", FieldType::Bool);
        let row = json!({ "active": null });
        let html = render_value_json(&row, &f_bool);
        assert!(html.contains("rcms-bool no"));
    }

    #[test]
    fn render_value_json_integers_render_unadorned() {
        let f = field("count", "count", FieldType::I64);
        let row = json!({ "count": 42 });
        assert_eq!(render_value_json(&row, &f), "42");
    }

    /// A list shows a time people can read, not RFC 3339 with microseconds.
    #[test]
    fn a_datetime_cell_is_readable() {
        let f = field("at", "at", FieldType::DateTime);
        for (stored, shown) in [
            ("2026-01-31T14:05:09.123456Z", "2026-01-31 14:05:09 UTC"),
            ("2026-01-31T14:05:09+02:00", "2026-01-31 12:05:09 UTC"),
            ("<odd>", "&lt;odd&gt;"),
        ] {
            assert_eq!(render_value_json(&json!({ "at": stored }), &f), shown);
        }
    }

    /// A title is one line; a stored line break still gets a `<textarea>`.
    #[test]
    fn strings_up_to_255_are_one_line() {
        let mut f = field("title", "title", FieldType::String);
        f.max_length = Some(255);
        assert!(render_input(&f, "", false).contains(r#"type="text""#));
        assert!(render_input(&f, "a\nb", false).contains("<textarea"));
        f.max_length = Some(256);
        assert!(render_input(&f, "", false).contains("<textarea"));
    }

    #[test]
    fn render_value_json_strings_are_html_escaped() {
        let f = field("title", "title", FieldType::String);
        let row = json!({ "title": "<script>alert('xss')</script>" });
        let html = render_value_json(&row, &f);
        assert!(html.contains("&lt;script"));
        assert!(!html.contains("<script"));
    }

    #[test]
    fn read_value_as_string_json_handles_supported_types() {
        let row = json!({ "id": 42, "name": "alice" });
        assert_eq!(
            read_value_as_string_json(&row, &field("id", "id", FieldType::I64)),
            Some("42".into())
        );
        assert_eq!(
            read_value_as_string_json(&row, &field("name", "name", FieldType::String)),
            Some("alice".into())
        );
        // Bool and Date aren't supported as PK/FK key shapes — return None.
        let row = json!({ "active": true });
        assert_eq!(
            read_value_as_string_json(&row, &field("active", "active", FieldType::Bool)),
            None
        );
    }

    /// A `1`/`0` bool checks and unchecks the box like `true`/`false`.
    #[test]
    fn integer_bool_renders_as_a_checkbox_value() {
        let f = field("flag", "flag", FieldType::Bool);
        for (v, want) in [
            (json!(1), "true"),
            (json!(0), "false"),
            (json!(true), "true"),
        ] {
            let row = json!({ "flag": v });
            assert_eq!(render_value_for_input_json(&row, &f), want);
        }
        assert!(render_value_json(&json!({ "flag": 1 }), &f).contains("yes"));
    }

    /// Joined and JSON-read bool cells turn `1`/`0` into `true`/`false`.
    #[test]
    fn integer_bool_reads_as_a_bool_in_joined_and_json_cells() {
        let f = field("flag", "flag", FieldType::Bool);
        for (v, want) in [(json!(1), true), (json!(0), false), (json!(true), true)] {
            let joined = json!({ "a__flag": v.clone() });
            assert_eq!(
                read_joined_value_as_html_json(&joined, "a", &f).as_deref(),
                Some(if want { "true" } else { "false" })
            );
            assert_eq!(
                read_value_as_json_from_json(&json!({ "flag": v }), &f),
                json!(want)
            );
        }
    }

    #[test]
    fn read_value_as_string_at_json_uses_custom_key() {
        let row = json!({ "facet_value": 7 });
        let f = field("id", "id", FieldType::I64);
        assert_eq!(
            read_value_as_string_at_json(&row, &f, "facet_value"),
            Some("7".into())
        );
    }

    #[test]
    fn read_joined_value_as_html_json_reads_prefixed_key() {
        let row = json!({ "author__name": "Ada Lovelace" });
        let f = field("name", "name", FieldType::String);
        assert_eq!(
            read_joined_value_as_html_json(&row, "author", &f),
            Some("Ada Lovelace".into())
        );
    }

    #[test]
    fn read_joined_value_as_html_json_returns_none_for_left_join_miss() {
        let row = json!({ "author__name": null });
        let f = field("name", "name", FieldType::String);
        assert_eq!(read_joined_value_as_html_json(&row, "author", &f), None);
    }

    #[test]
    fn read_value_as_json_from_json_passes_through_numbers() {
        let row = json!({ "count": 7 });
        let f = field("count", "count", FieldType::I64);
        let v = read_value_as_json_from_json(&row, &f);
        assert_eq!(v, json!(7));
    }

    /// `#[rustango(choices = "...")]` swaps the rendered `<input>` for a
    /// `<select>` populated with the declared options, with the current
    /// value pre-selected. NULL columns get a blank leading option so
    /// the user can clear the field; NOT NULL columns omit it.
    #[test]
    fn render_input_emits_select_when_choices_present() {
        let mut f = field("status", "status", FieldType::String);
        f.choices = Some(&[("draft", "Draft"), ("published", "Published")]);
        f.nullable = false;

        let html = render_input(&f, "published", false);
        assert!(
            html.starts_with("<select "),
            "expected <select>, got: {html}"
        );
        assert!(html.contains(r#"<option value="draft">Draft</option>"#));
        assert!(html.contains(r#"<option value="published" selected>Published</option>"#));
        assert!(
            !html.contains(r#"<option value="">"#),
            "NOT NULL field should not have empty option, got: {html}"
        );
        assert!(html.contains(" required"));
    }

    #[test]
    fn render_input_choices_include_blank_option_when_nullable() {
        let mut f = field("status", "status", FieldType::String);
        f.choices = Some(&[("a", "Alpha"), ("b", "Beta")]);
        f.nullable = true;

        let html = render_input(&f, "", false);
        assert!(html.contains(r#"<option value=""></option>"#));
        // No selection ⇒ no "selected" attribute on any option
        assert!(!html.contains("selected"));
        // Nullable ⇒ no `required` attribute
        assert!(!html.contains(" required"));
    }

    #[test]
    fn render_input_nullable_bool_is_a_tri_state_select() {
        let f = field("flag", "flag", FieldType::Bool);
        let html = render_input(&f, "", false);
        assert!(html.starts_with("<select"), "{html}");
        assert!(
            html.contains(r#"<option value="" selected>Unknown</option>"#),
            "{html}"
        );
        assert!(render_input(&f, "false", false).contains(r#"value="false" selected"#));
        let not_null = FieldSchema {
            nullable: false,
            ..f
        };
        assert!(render_input(&not_null, "true", false).contains(r#"type="checkbox""#));
    }

    #[test]
    fn render_input_choices_escape_html() {
        let mut f = field("status", "status", FieldType::String);
        f.choices = Some(&[(r#"<a>"#, r#"<b>"#)]);
        f.nullable = false;

        let html = render_input(&f, "<a>", false);
        assert!(html.contains("&lt;a&gt;"));
        assert!(html.contains("&lt;b&gt;"));
        assert!(!html.contains("<a>"));
        assert!(!html.contains("<b>"));
    }

    /// A locked input is never read back, so it must not block submit.
    #[test]
    fn locked_input_is_not_required() {
        let f = field("created_at", "created_at", FieldType::DateTime);
        let html = render_input(&f, "", true);
        assert!(html.contains(" readonly"), "{html}");
        assert!(!html.contains(" required"), "{html}");
    }

    /// The password widget never echoes the stored value.
    #[test]
    fn password_widget_never_echoes_the_value() {
        let mut f = field("password_hash", "password_hash", FieldType::String);
        f.nullable = false;
        let html = render_input_with_widget(&f, "$argon2id$stored", false, Some("password"));
        assert!(!html.contains("argon2"), "{html}");
        assert!(html.contains(" required"), "{html}");
    }

    /// `#[rustango(blank)]` drops the `required` HTML attribute even
    /// on NOT NULL columns: the form may submit empty because an empty
    /// string is not NULL.
    #[test]
    fn render_input_blank_drops_required_on_not_null_column() {
        let mut f = field("subtitle", "subtitle", FieldType::String);
        f.nullable = false; // DB-side NOT NULL
        f.blank = true; // form-side allow empty
        f.max_length = Some(50);

        let html = render_input(&f, "", false);
        assert!(
            !html.contains(" required"),
            "blank=true should drop `required`, got: {html}"
        );
    }

    /// NOT NULL + blank=false (default) still emits `required`.
    #[test]
    fn render_input_keeps_required_on_not_null_when_blank_false() {
        let mut f = field("title", "title", FieldType::String);
        f.nullable = false;
        f.blank = false;
        f.max_length = Some(50);

        let html = render_input(&f, "", false);
        assert!(
            html.contains(" required"),
            "NOT NULL non-blank field should be required, got: {html}"
        );
    }
}
