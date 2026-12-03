//! The `FromRow` impl.

use crate::rustango_root;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn from_row_impl_tokens(
    struct_name: &syn::Ident,
    from_row_inits: &[TokenStream2],
    from_row_inits_my: &[TokenStream2],
) -> TokenStream2 {
    let root = rustango_root();
    // The Postgres impl is always emitted — every rustango build pulls in
    // sqlx-postgres via the default `postgres` feature. The MySQL impl is
    // routed through `#root::__impl_my_from_row!`, a cfg-gated
    // macro_rules whose body collapses to nothing when rustango is built
    // without the `mysql` feature. No user-facing feature shim required.
    //
    // The macro_rules pattern expects `[ field: expr, … ]` — we need to
    // re-shape `from_row_inits` (each token is `field: row.try_get(...)`)
    // back into a comma-separated list inside square brackets. Since each
    // entry is already in `field: expr` shape, the existing tokens slot in.
    quote! {
        #[cfg(feature = "postgres")]
        impl<'r> #root::__rt::sql::sqlx::FromRow<'r, #root::__rt::sql::sqlx::postgres::PgRow>
            for #struct_name
        {
            fn from_row(
                row: &'r #root::__rt::sql::sqlx::postgres::PgRow,
            ) -> ::core::result::Result<Self, #root::__rt::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self {
                    #( #from_row_inits ),*
                })
            }
        }

        #root::__rt::__impl_my_from_row!(#struct_name, |row| {
            #( #from_row_inits_my ),*
        });

        #root::__rt::__impl_sqlite_from_row!(#struct_name, |row| {
            #( #from_row_inits ),*
        });
    }
}
