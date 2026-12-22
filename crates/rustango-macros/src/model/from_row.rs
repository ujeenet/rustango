//! The `FromRow` impl.

use crate::rustango_root;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn from_row_impl_tokens(
    struct_name: &syn::Ident,
    from_row_inits: &[TokenStream2],
    from_row_inits_my: &[TokenStream2],
    from_row_inits_at: &[TokenStream2],
    from_row_inits_at_my: &[TokenStream2],
    type_checks_at: &[TokenStream2],
    type_checks_at_my: &[TokenStream2],
) -> TokenStream2 {
    let root = rustango_root();
    // Each backend's impl goes through a cfg-gated `macro_rules` in rustango,
    // so the gate is checked against rustango's features, not the app's.
    quote! {
        #root::__rt::__impl_pg_from_row!(#struct_name, |row| {
            #( #from_row_inits ),*
        } at |at| {
            #( #from_row_inits_at ),*
        } types [ #( #type_checks_at ),* ]);

        #root::__rt::__impl_my_from_row!(#struct_name, |row| {
            #( #from_row_inits_my ),*
        } at |at| {
            #( #from_row_inits_at_my ),*
        } types [ #( #type_checks_at_my ),* ]);

        // SQLite types each value, not the column: its cells keep the check.
        #root::__rt::__impl_sqlite_from_row!(#struct_name, |row| {
            #( #from_row_inits ),*
        } at |at| {
            #( #from_row_inits_at ),*
        });
    }
}
