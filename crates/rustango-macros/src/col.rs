//! `col!(Model::field)` — a field's column type, for `ForeignKey`'s `On`.

use crate::rustango_root;
use crate::util::parse::{field_col_hash, ident_name};
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn expand_col(input: TokenStream2) -> TokenStream2 {
    match expand(input) {
        Ok(t) => t,
        Err(e) => e.to_compile_error(),
    }
}

fn expand(input: TokenStream2) -> syn::Result<TokenStream2> {
    let mut path: syn::Path = syn::parse2(input)?;
    let field = match path.segments.pop() {
        Some(last) if !path.segments.is_empty() && last.value().arguments.is_empty() => {
            last.into_value().ident
        }
        _ => {
            return Err(syn::Error::new_spanned(
                &path,
                "expected `Model::field`, e.g. `col!(Country::code)`",
            ))
        }
    };
    // `Model::` leaves a trailing `::`; drop it so the path is a type.
    let model = {
        let segments = path.segments.into_iter();
        syn::Path {
            leading_colon: path.leading_colon,
            segments: segments.collect(),
        }
    };
    let root = rustango_root();
    let hash = field_col_hash(&ident_name(&field));
    Ok(quote! {
        <#model as #root::__rt::core::__FieldCol<#hash>>::Col
    })
}
