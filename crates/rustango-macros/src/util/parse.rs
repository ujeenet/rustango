//! Small parsing and identifier helpers shared by the derives.

use quote::quote;
use std::fmt::Write as _;

/// A field's name without the `r#` of a raw ident: `r#type` is `type`.
pub(crate) fn ident_name(ident: &syn::Ident) -> String {
    syn::ext::IdentExt::unraw(ident).to_string()
}

/// The ident for a field named `name`, raw when it is a keyword (`type` → `r#type`).
pub(crate) fn ident_from_name(name: &str, span: proc_macro2::Span) -> syn::Ident {
    match syn::parse_str::<syn::Ident>(name) {
        Ok(mut ident) => {
            ident.set_span(span);
            ident
        }
        Err(_) => syn::Ident::new_raw(name, span),
    }
}

/// `name` as written in an attribute, as an ident (a keyword becomes raw).
/// `syn::Ident::new` panics on what is no name; this is an error at the string.
pub(crate) fn parse_ident(name: &str, span: proc_macro2::Span) -> syn::Result<syn::Ident> {
    let mut ident = syn::parse_str::<syn::Ident>(name)
        .or_else(|_| syn::parse_str::<syn::Ident>(&format!("r#{name}")))
        .map_err(|_| syn::Error::new(span, format!("`{name}` is not a valid Rust name")))?;
    ident.set_span(span);
    Ok(ident)
}

/// The ident written as `key = "..."`. See [`parse_ident`].
pub(crate) fn ident_value(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<syn::Ident> {
    let s: syn::LitStr = meta.value()?.parse()?;
    parse_ident(s.value().trim(), s.span())
}

/// A flag attribute: `#[rustango(key)]` or `#[rustango(key = true)]`.
/// `= false` is refused: off is the default, so the attribute is a no-op.
pub(crate) fn parse_flag(meta: &syn::meta::ParseNestedMeta<'_>, key: &str) -> syn::Result<()> {
    if meta.input.peek(syn::Token![=]) {
        let lit: syn::LitBool = meta.value()?.parse()?;
        if !lit.value {
            return Err(syn::Error::new(
                lit.span(),
                format!("`{key} = false` is the default; remove the attribute"),
            ));
        }
    }
    Ok(())
}

/// "unknown rustango <what> attribute `key`", with the nearest key and the full list.
pub(crate) fn unknown_key_error(
    meta: &syn::meta::ParseNestedMeta<'_>,
    what: &str,
    keys: &[&str],
) -> syn::Error {
    let path = &meta.path;
    let got = path
        .get_ident()
        .map_or_else(|| quote!(#path).to_string(), ToString::to_string);
    let mut msg = format!("unknown rustango {what} attribute `{got}`");
    if let Some(near) = keys
        .iter()
        .map(|k| (edit_distance(&got, k), *k))
        .filter(|(d, k)| *d <= 2.max(k.len() / 4))
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k)
    {
        let _ = write!(msg, "; did you mean `{near}`?");
    }
    let _ = write!(msg, " Supported: {}", keys.join(", "));
    meta.error(msg)
}

/// Levenshtein distance, for "did you mean" hints.
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Parse a signed integer literal, accepting optional leading `-`.
pub(crate) fn parse_signed_i64(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<i64> {
    let expr: syn::Expr = meta.value()?.parse()?;
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Int(lit),
            ..
        }) => lit.base10_parse::<i64>(),
        syn::Expr::Unary(syn::ExprUnary {
            op: syn::UnOp::Neg(_),
            expr,
            ..
        }) => {
            if let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Int(lit),
                ..
            }) = *expr
            {
                let v: i64 = lit.base10_parse()?;
                Ok(-v)
            } else {
                Err(syn::Error::new_spanned(expr, "expected integer literal"))
            }
        }
        other => Err(syn::Error::new_spanned(
            other,
            "expected integer literal (signed)",
        )),
    }
}

/// Reject table names that won't survive SQL identifier
/// derivation downstream. Postgres' regular-identifier rule
/// (`[a-zA-Z_][a-zA-Z0-9_]*`) is the safe shape: it round-trips
/// through the framework's unquoted FK / index / constraint name
/// emission without surprises. We also disallow leading-digit and
/// the empty string for clarity.
///
/// Reserved-word collisions (`select`, `from`, …) aren't flagged
/// here — those produce a runtime error from the SQL parser,
/// which is loud enough; statically enumerating reserved words
/// across the three supported dialects is more friction than help.
pub(crate) fn validate_table_name(name: &str, span: proc_macro2::Span) -> syn::Result<()> {
    validate_sql_identifier(name, "table", span)
}

/// Reject SQL identifiers that compile but break downstream SQL
/// generation. Same rule for tables and columns: `[a-zA-Z_][a-zA-Z0-9_]*`.
/// `kind` is "table" / "column" — used for the error message so users
/// see which attribute caused the failure.
pub(crate) fn validate_sql_identifier(
    name: &str,
    kind: &str,
    span: proc_macro2::Span,
) -> syn::Result<()> {
    if name.is_empty() {
        return Err(syn::Error::new(
            span,
            format!("`{kind} = \"\"` is not a valid SQL identifier"),
        ));
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(syn::Error::new(
            span,
            format!("{kind} name `{name}` must start with a letter or underscore (got {first:?})"),
        ));
    }
    for c in chars {
        if !(c.is_ascii_alphanumeric() || c == '_') {
            return Err(syn::Error::new(
                span,
                format!(
                    "{kind} name `{name}` contains invalid character {c:?} — \
                     SQL identifiers must match `[a-zA-Z_][a-zA-Z0-9_]*`. \
                     Hyphens in particular break FK / index name derivation \
                     downstream; use underscores instead (e.g. `{}`)",
                    name.replace(|x: char| !x.is_ascii_alphanumeric() && x != '_', "_"),
                ),
            ));
        }
    }
    Ok(())
}

pub(crate) fn to_snake_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (i, ch) in s.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// The `H` of `__FieldCol<H>` for a field: FNV-1a of its unraw name. The
/// derive and `col!` both call this, so the two always agree.
pub(crate) fn field_col_hash(name: &str) -> u64 {
    name.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// `tokens` with every `Self` replaced by `name`, for a field type copied
/// outside the model's own impls.
pub(crate) fn replace_self(
    tokens: proc_macro2::TokenStream,
    name: &syn::Ident,
) -> proc_macro2::TokenStream {
    use proc_macro2::{Group, TokenTree};
    tokens
        .into_iter()
        .map(|tt| match tt {
            TokenTree::Ident(i) if i == "Self" => TokenTree::Ident(name.clone()),
            TokenTree::Group(g) => {
                let mut out = Group::new(g.delimiter(), replace_self(g.stream(), name));
                out.set_span(g.span());
                TokenTree::Group(out)
            }
            other => other,
        })
        .collect()
}
