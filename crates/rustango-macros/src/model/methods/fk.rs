//! Aliased-row decoders for `select_related` joins.

use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn emit_aliased_row_helper(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx { fields, .. } = *cx;
    let root = &cx.root;
    let from_aliased_row_inits = &fields.from_aliased_row_inits;
    quote! {
        /// Decode a row's aliased target columns (produced by
        /// `select_related`'s LEFT JOIN) into a fresh instance of
        /// this model. Reads each column via
        /// `format!("{prefix}__{col}")`, matching the alias the
        /// SELECT writer emitted. Slice 9.0d.
        #[doc(hidden)]
        #[cfg(feature = "postgres")]
        pub fn __rustango_from_aliased_row(
            row: &#root::__rt::sql::sqlx::postgres::PgRow,
            prefix: &str,
        ) -> ::core::result::Result<Self, #root::__rt::sql::sqlx::Error> {
            ::core::result::Result::Ok(Self {
                #( #from_aliased_row_inits ),*
            })
        }
    }
}

pub(crate) fn emit_aliased_row_helper_my(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        struct_name,
        fields,
        ..
    } = *cx;
    let root = &cx.root;
    // v0.23.0-batch8 — MySQL counterpart, gated through the
    // cfg-aware macro_rules so PG-only builds expand to nothing.
    let from_aliased_row_inits_my = &fields.from_aliased_row_inits_my;
    quote! {
        #root::__rt::__impl_my_aliased_row_decoder!(#struct_name, |row, prefix| {
            #( #from_aliased_row_inits_my ),*
        });
    }
}

pub(crate) fn emit_aliased_row_helper_sqlite(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        struct_name,
        fields,
        ..
    } = *cx;
    let from_aliased_row_inits = &fields.from_aliased_row_inits;
    let root = &cx.root;
    // v0.27 Phase 3 — SQLite counterpart, same hygiene-aware closure
    // pattern + cfg gate on the `sqlite` feature.
    quote! {
        #root::__rt::__impl_sqlite_aliased_row_decoder!(#struct_name, |row, prefix| {
            #( #from_aliased_row_inits ),*
        });
    }
}
