//! Aliased-row decoders for `select_related` joins.

use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn emit_aliased_row_helper(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        struct_name,
        fields,
        ..
    } = *cx;
    let root = &cx.root;
    // Decodes `select_related`'s aliased columns (`{prefix}__{col}`) into a
    // fresh instance; gated in rustango like its MySQL / SQLite twins.
    let from_aliased_row_inits = &fields.from_aliased_row_inits;
    quote! {
        #root::__rt::__impl_pg_aliased_row_decoder!(#struct_name, |row, prefix| {
            #( #from_aliased_row_inits ),*
        });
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
