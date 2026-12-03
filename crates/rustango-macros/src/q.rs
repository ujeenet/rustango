//! `Q!`: the typed filter-expression macro.

use crate::rustango_root;
use crate::util::parse::{ident_from_name, ident_name};
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

/// Parse form for `Q!()` — `<TypePath>.<Ident> = <Expr>`.
pub(crate) struct QInput {
    base_path: syn::Path,
    field: syn::Ident,
    value: syn::Expr,
}

impl syn::parse::Parse for QInput {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let base_path: syn::Path = input.parse()?;
        input.parse::<syn::Token![.]>()?;
        let field: syn::Ident = input.parse()?;
        input.parse::<syn::Token![=]>()?;
        let value: syn::Expr = input.parse()?;
        Ok(QInput {
            base_path,
            field,
            value,
        })
    }
}

pub(crate) fn expand_q(input: TokenStream2) -> syn::Result<TokenStream2> {
    let q: QInput = syn::parse2(input)?;
    let root = rustango_root();
    let field_str = ident_name(&q.field);
    let field_span = q.field.span();
    let (base, suffix) = match field_str.find("__") {
        Some(idx) => (&field_str[..idx], &field_str[idx + 2..]),
        None => (field_str.as_str(), ""),
    };
    if base.is_empty() {
        return Err(syn::Error::new(
            field_span,
            "Q!(): field name is empty before `__` suffix",
        ));
    }
    let base_ident = ident_from_name(base, field_span);
    let value = &q.value;
    let path = &q.base_path;

    // Most suffixes map directly to a Column method with the value
    // forwarded unchanged. Some need value-shape massaging (wildcards
    // for LIKE-family, tuple destructure for BETWEEN, literal-bool for
    // ISNULL). Unknown suffixes fail the build.
    let expanded = match suffix {
        "" | "exact" => quote! {
            #root::__rt::core::Column::eq(#path::#base_ident, #value)
        },
        "ne" => quote! {
            #root::__rt::core::Column::ne(#path::#base_ident, #value)
        },
        "gt" => quote! {
            #root::__rt::core::Column::gt(#path::#base_ident, #value)
        },
        "gte" => quote! {
            #root::__rt::core::Column::gte(#path::#base_ident, #value)
        },
        "lt" => quote! {
            #root::__rt::core::Column::lt(#path::#base_ident, #value)
        },
        "lte" => quote! {
            #root::__rt::core::Column::lte(#path::#base_ident, #value)
        },
        // The escaped-LIKE lookups delegate to the typed Column
        // methods, which escape the value and pair it with the
        // *Escaped ops so `%` / `_` match literally on every dialect
        // (#1257) — the macro no longer owns any pattern wrapping.
        "iexact" => quote! {
            #root::__rt::core::Column::iexact(#path::#base_ident, ::std::string::ToString::to_string(&(#value)))
        },
        "contains" => quote! {
            #root::__rt::core::Column::contains(#path::#base_ident, ::std::string::ToString::to_string(&(#value)))
        },
        "icontains" => quote! {
            #root::__rt::core::Column::icontains(#path::#base_ident, ::std::string::ToString::to_string(&(#value)))
        },
        "startswith" => quote! {
            #root::__rt::core::Column::startswith(#path::#base_ident, ::std::string::ToString::to_string(&(#value)))
        },
        "istartswith" => quote! {
            #root::__rt::core::Column::istartswith(#path::#base_ident, ::std::string::ToString::to_string(&(#value)))
        },
        "endswith" => quote! {
            #root::__rt::core::Column::endswith(#path::#base_ident, ::std::string::ToString::to_string(&(#value)))
        },
        "iendswith" => quote! {
            #root::__rt::core::Column::iendswith(#path::#base_ident, ::std::string::ToString::to_string(&(#value)))
        },
        "in" => quote! {
            #root::__rt::core::Column::is_in(#path::#base_ident, #value)
        },
        "not_in" => quote! {
            #root::__rt::core::Column::not_in(#path::#base_ident, #value)
        },
        "isnull" => {
            // Must be a bool literal at macro time so we can route to
            // is_null vs is_not_null without a runtime branch.
            let b = match value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Bool(b),
                    ..
                }) => b.value(),
                _ => {
                    return Err(syn::Error::new_spanned(
                        value,
                        "Q!(): `__isnull` requires a `true` or `false` literal",
                    ));
                }
            };
            if b {
                quote! { #root::__rt::core::Column::is_null(#path::#base_ident) }
            } else {
                quote! { #root::__rt::core::Column::is_not_null(#path::#base_ident) }
            }
        }
        "between" => {
            // Accept a tuple literal `(lo, hi)`.
            let tuple = match value {
                syn::Expr::Tuple(t) if t.elems.len() == 2 => t,
                _ => {
                    return Err(syn::Error::new_spanned(
                        value,
                        "Q!(): `__between` requires a tuple literal `(lo, hi)`",
                    ));
                }
            };
            let lo = &tuple.elems[0];
            let hi = &tuple.elems[1];
            quote! { #root::__rt::core::Column::between(#path::#base_ident, #lo, #hi) }
        }
        "regex" => quote! {
            #root::__rt::core::Column::regex(#path::#base_ident, #value)
        },
        "iregex" => quote! {
            #root::__rt::core::Column::iregex(#path::#base_ident, #value)
        },
        _ => {
            return Err(syn::Error::new(
                field_span,
                format!(
                    "Q!(): unknown lookup suffix `__{}`. Supported: __exact / __iexact / __ne / __gt / __gte / __lt / __lte / __contains / __icontains / __startswith / __istartswith / __endswith / __iendswith / __in / __not_in / __isnull / __between / __regex / __iregex",
                    suffix
                ),
            ));
        }
    };
    Ok(expanded)
}
