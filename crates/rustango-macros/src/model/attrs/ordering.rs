//! Comma-list attribute values: ordering, together-sets, fieldsets and friends.

use crate::util::parse::parse_ident;
use syn::LitStr;

/// Split a comma-separated field-name list (e.g. `"name, office"`) into
/// owned field names, trimming whitespace and skipping empty entries.
/// Field-name validation against the model is done by the caller.
pub(crate) fn split_field_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Shared parser for `unique_together` and `index_together` container
/// attrs. Accepts both shapes:
///
///   * `attr = "col1, col2"`              — auto-derived index name.
///   * `attr(columns = "col1, col2", name = "...")` — explicit name.
///
/// Returns `(columns, name)`.
pub(crate) fn parse_together_attr(
    meta: &syn::meta::ParseNestedMeta<'_>,
    attr: &str,
    written: &str,
) -> syn::Result<(Vec<String>, Option<String>)> {
    // Disambiguate by whether the next token is `=` (key-value) or
    // `(` (parenthesized).
    if meta.input.peek(syn::Token![=]) {
        let cols_lit: LitStr = meta.value()?.parse()?;
        let columns = split_field_list(&cols_lit.value());
        check_together_columns(meta, attr, written, &columns)?;
        return Ok((columns, None));
    }
    let mut columns: Option<Vec<String>> = None;
    let mut name: Option<String> = None;
    meta.parse_nested_meta(|inner| {
        if inner.path.is_ident("columns") {
            let s: LitStr = inner.value()?.parse()?;
            columns = Some(split_field_list(&s.value()));
            return Ok(());
        }
        if inner.path.is_ident("name") {
            let s: LitStr = inner.value()?.parse()?;
            name = Some(s.value());
            return Ok(());
        }
        Err(inner.error("unknown sub-attribute (supported: `columns`, `name`)"))
    })?;
    let columns = columns.ok_or_else(|| {
        meta.error(format!(
            "{attr}(...) requires a `columns = \"col1, col2\"` argument",
        ))
    })?;
    check_together_columns(meta, attr, written, &columns)?;
    Ok((columns, name))
}

pub(crate) fn check_together_columns(
    meta: &syn::meta::ParseNestedMeta<'_>,
    attr: &str,
    written: &str,
    columns: &[String],
) -> syn::Result<()> {
    if columns.len() < 2 {
        let flag = if attr == "unique_together" {
            "unique"
        } else {
            "index"
        };
        let single = format!("#[{written}({flag})] on the field");
        return Err(meta.error(format!(
            "{attr} expects two or more columns; for a single-column equivalent use {single}",
        )));
    }
    Ok(())
}

/// Parse the fieldsets DSL: pipe-separated sections, optional
/// `"Title:"` prefix on each, comma-separated field names after.
/// Examples:
/// * `"name, office"` → one untitled section with two fields
/// * `"Identity: name, office | Metadata: created_at"` → two titled
///   sections
///
/// Returns `(title, fields)` pairs. Title is `""` when no prefix.
pub(crate) fn parse_fieldset_list(raw: &str) -> Vec<(String, Vec<String>)> {
    raw.split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|section| {
            // Split off an optional `Title:` prefix (first colon).
            let (title, rest) = match section.split_once(':') {
                Some((title, rest)) if !title.contains(',') => (title.trim().to_owned(), rest),
                _ => (String::new(), section),
            };
            let fields = split_field_list(rest);
            (title, fields)
        })
        .collect()
}

/// The value of `key = "..."`, read by `parse`, with the string's span.
pub(crate) fn listed<T>(
    meta: &syn::meta::ParseNestedMeta<'_>,
    parse: impl FnOnce(&LitStr) -> syn::Result<T>,
) -> syn::Result<Option<(T, proc_macro2::Span)>> {
    let lit: LitStr = meta.value()?.parse()?;
    Ok(Some((parse(&lit)?, lit.span())))
}

/// [`split_field_list`] for [`listed`].
pub(crate) fn field_list(lit: &LitStr) -> syn::Result<Vec<String>> {
    Ok(split_field_list(&lit.value()))
}

/// `(left, right)` of each `left:right` entry; one with a half missing is refused.
fn pair_list(lit: &LitStr, shape: &str) -> syn::Result<Vec<(String, String)>> {
    split_field_list(&lit.value())
        .into_iter()
        .map(|entry| match entry.split_once(':') {
            Some((left, right)) if !left.trim().is_empty() && !right.trim().is_empty() => {
                Ok((left.trim().to_owned(), right.trim().to_owned()))
            }
            _ => Err(malformed(lit, &entry, shape)),
        })
        .collect()
}

fn malformed(lit: &LitStr, entry: &str, shape: &str) -> syn::Error {
    syn::Error::new(
        lit.span(),
        format!("`{entry}` is not of the form `{shape}`"),
    )
}

/// Parse `prepopulated_fields = "target:source[+src2,...]"`: each
/// comma-separated entry maps a target field to its source fields.
pub(crate) fn parse_prepopulated_list(lit: &LitStr) -> syn::Result<Vec<(String, Vec<String>)>> {
    const SHAPE: &str = "target:source+source2";
    pair_list(lit, SHAPE)?
        .into_iter()
        .map(|(target, sources)| {
            let names: Vec<String> = sources.split('+').map(|s| s.trim().to_owned()).collect();
            if names.iter().any(String::is_empty) {
                return Err(malformed(lit, &format!("{target}:{sources}"), SHAPE));
            }
            Ok((target, names))
        })
        .collect()
}

/// Parse `formfield_overrides = "field:widget,field2:widget2"`. The widget is
/// an ident: the derive emits it as a path, so an unknown one does not compile.
pub(crate) fn parse_formfield_overrides(lit: &LitStr) -> syn::Result<Vec<(String, syn::Ident)>> {
    pair_list(lit, "field:widget")?
        .into_iter()
        .map(|(field, widget)| Ok((field, parse_ident(&widget, lit.span())?)))
        .collect()
}

/// The column of a sort entry, and whether it sorts descending:
/// `-name` does, `name` and `+name` do not.
pub(crate) fn split_direction(entry: &str) -> (&str, bool) {
    let entry = entry.trim();
    let (name, desc) = match entry.strip_prefix('-') {
        Some(name) => (name, true),
        None => (entry.strip_prefix('+').unwrap_or(entry), false),
    };
    (name.trim(), desc)
}

/// Parse an ordering list into `(field_name, desc)` pairs, in the same
/// order as the input. See [`split_direction`].
pub(crate) fn parse_ordering_list(lit: &LitStr) -> syn::Result<Vec<(String, bool)>> {
    split_field_list(&lit.value())
        .iter()
        .map(|entry| match split_direction(entry) {
            ("", _) => Err(malformed(lit, entry, "field, -field or +field")),
            (name, desc) => Ok((name.to_owned(), desc)),
        })
        .collect()
}
