//! The inherent `impl Model { ... }` core and the shortcut trait impls:
//! one emitter per method family.

mod audit;
mod bulk;
mod crud;
mod delete;
mod fk;
mod insert;
mod pk;
mod query;
mod save;
mod soft_delete;
mod tx;

use crate::model::fields::{CollectedFields, ColumnEntry};
use crate::model::relations::{fk_pk_access_impl_tokens, load_related_impl_tokens};
use crate::rustango_root;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

/// The inherent methods every model keeps, frozen for 1.x; a field may not
/// take these names, nor the `__rustango_` prefix.
pub(crate) const FROZEN_INHERENT: &[&str] = &[
    "objects",
    "insert",
    "insert_on",
    "insert_tx",
    "save",
    "save_on",
    "save_tx",
    "save_if",
    "save_if_on",
    "delete",
    "delete_on",
    "delete_tx",
];

/// What every method emitter reads: the derive input, already analysed.
pub(crate) struct ModelCtx<'a> {
    pub(crate) root: TokenStream2,
    pub(crate) struct_name: &'a syn::Ident,
    pub(crate) fields: &'a CollectedFields,
    pub(crate) primary_key: Option<&'a (syn::Ident, String)>,
    pub(crate) audited_fields: Option<&'a [&'a ColumnEntry]>,
    pub(crate) upsert_unique: Option<&'a [String]>,
    pub(crate) manager_fns: &'a [syn::Ident],
    /// `save_if`'s `expected`, typed as the column's value, as a `SqlValue`.
    pub(crate) expected_value: TokenStream2,
    pub(crate) save_ret: TokenStream2,
    pub(crate) save_keep: TokenStream2,
}

impl ModelCtx<'_> {
    // The one statement-level write path: `_on` (refusing audited models)
    // and `_tx` share these `__rustango_*_exec` bodies; non-audited `&Pool`
    // methods forward to them too.
    pub(crate) fn refuse(&self, method: &str) -> TokenStream2 {
        let root = &self.root;
        let reason = format!("`{method}` cannot audit; use the `&Pool` method");
        quote!(#root::__rt::sql::__macro_internals::refuse_audited::<Self>(#reason)?;)
    }
}

/// Items for each impl the derive emits: the frozen inherent core, and the
/// bodies of the prelude shortcut traits that depend on the model.
#[derive(Default)]
pub(crate) struct Parts {
    pub(crate) inherent: TokenStream2,
    pub(crate) model_sc: TokenStream2,
    pub(crate) pk_sc: TokenStream2,
    pub(crate) soft_sc: TokenStream2,
    pub(crate) upsert: TokenStream2,
    pub(crate) insert_or_ignore: TokenStream2,
}

pub(crate) fn inherent_impl_tokens(
    struct_name: &syn::Ident,
    fields: &CollectedFields,
    primary_key: Option<&(syn::Ident, String)>,
    column_consts: &TokenStream2,
    audited_fields: Option<&[&ColumnEntry]>,
    upsert_unique: Option<&[String]>,
    manager_fns: &[syn::Ident],
) -> TokenStream2 {
    let root = rustango_root();
    let expected_value = quote! {
        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
            ::core::convert::Into::<C::Value>::into(expected)
        )
    };
    let save_ret = quote!(::core::result::Result<u64, #root::__rt::sql::ExecError>);
    let save_keep = quote!(matches!(_saved, ::core::result::Result::Ok(n) if n > 0));
    let cx = ModelCtx {
        root: root.clone(),
        struct_name,
        fields,
        primary_key,
        audited_fields,
        upsert_unique,
        manager_fns,
        expected_value,
        save_ret,
        save_keep,
    };
    let cx = &cx;
    let mut parts = Parts::default();
    let extra_manager_fns = query::emit_manager_fns(cx);
    parts.inherent.extend(insert::emit_insert(cx));
    let (bulk_inherent, bulk_sc) = bulk::emit_bulk_insert(cx);
    parts.inherent.extend(bulk_inherent);
    parts.model_sc.extend(bulk_sc);
    let (upsert_inherent, upsert_sc) = bulk::emit_bulk_upsert(cx);
    parts.inherent.extend(upsert_inherent);
    parts.model_sc.extend(upsert_sc);
    parts.pk_sc.extend(bulk::emit_bulk_update(cx));
    if let Some(save) = save::emit_save(cx) {
        parts.inherent.extend(save.inherent);
        parts.upsert.extend(save.upsert);
    }
    emit_pk_methods(cx, &mut parts);
    let pk_value_helper = pk::emit_pk_value_helper(cx);
    let aliased_row_helper = fk::emit_aliased_row_helper(cx);
    let aliased_row_helper_my = fk::emit_aliased_row_helper_my(cx);
    let aliased_row_helper_sqlite = fk::emit_aliased_row_helper_sqlite(cx);
    let load_related_impl = load_related_impl_tokens(struct_name, &fields.fk_relations);
    let has_pk_value_impl = pk::emit_has_pk_value_impl(cx);
    let fk_pk_access_impl = fk_pk_access_impl_tokens(struct_name, &fields.fk_relations);
    let assign_auto_pk_pool_impl = pk::emit_assign_auto_pk_pool_impl(cx);
    let shortcut_impls = shortcut_impl_tokens(cx, &parts);
    let inherent = &parts.inherent;

    quote! {
        impl #struct_name {
            /// Start a new `QuerySet` over this model.
            #[must_use]
            pub fn objects() -> #root::__rt::query::QuerySet<#struct_name> {
                #root::__rt::query::QuerySet::new()
            }

            #( #extra_manager_fns )*

            #inherent

            #pk_value_helper

            #column_consts
        }

        #shortcut_impls

        #aliased_row_helper

        #aliased_row_helper_my

        #aliased_row_helper_sqlite

        #load_related_impl

        #has_pk_value_impl

        #fk_pk_access_impl

        #assign_auto_pk_pool_impl
    }
}

/// The prelude shortcut trait impls; each trait without items for this
/// model (no PK, no soft delete …) is not implemented.
fn shortcut_impl_tokens(cx: &ModelCtx, parts: &Parts) -> TokenStream2 {
    let root = &cx.root;
    let name = cx.struct_name;
    let sc = quote!(#root::__rt::shortcuts);
    let Parts {
        model_sc,
        pk_sc,
        soft_sc,
        upsert,
        insert_or_ignore,
        ..
    } = parts;
    let mut out = quote! {
        impl #sc::__Sealed for #name {}
        impl #sc::ModelShortcuts for #name { #model_sc }
    };
    if cx.primary_key.is_some() {
        out.extend(quote!(impl #sc::PkShortcuts for #name { #pk_sc }));
    }
    if !soft_sc.is_empty() {
        out.extend(quote!(impl #sc::SoftDeleteShortcuts for #name { #soft_sc }));
    }
    if !upsert.is_empty() {
        out.extend(quote!(impl #sc::__Upsert for #name { #upsert }));
    }
    if !insert_or_ignore.is_empty() {
        out.extend(quote!(impl #sc::__InsertOrIgnore for #name { #insert_or_ignore }));
    }
    out
}

fn emit_pk_methods(cx: &ModelCtx, parts: &mut Parts) {
    let ModelCtx { primary_key, .. } = *cx;
    let root = &cx.root;
    let Some((pk_ident, pk_column)) = primary_key else {
        return;
    };
    let pk_column_lit = pk_column.as_str();
    let pool_delete_method = delete::emit_pool_delete(cx);
    let pool_insert_method = insert::emit_pool_insert(cx);
    let audit_entry_method = audit::emit_audit_entry(cx);
    let pool_save = save::emit_pool_save(cx);
    let tx_delete_method = tx::emit_tx_delete(cx);
    let tx_insert_method = tx::emit_tx_insert(cx);
    let tx_save_method = tx::emit_tx_save(cx);
    let refuse_delete = cx.refuse("delete_on");
    parts.inherent.extend(quote! {
        /// [`Self::delete`] on any [`#root::sql::SqlExecutor`]. An audited
        /// model refuses it: use [`Self::delete`].
        ///
        /// # Errors
        /// As [`Self::delete`].
        pub async fn delete_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
            &self,
            _executor: _E,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            #refuse_delete
            self.__rustango_delete_exec(_executor).await
        }

        #[doc(hidden)]
        pub async fn __rustango_delete_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
            &self,
            _executor: _E,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            let _query = #root::__rt::core::DeleteQuery::by_pk(
                <Self as #root::__rt::core::Model>::SCHEMA,
                #pk_column_lit,
                ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                    ::core::clone::Clone::clone(&self.#pk_ident)
                ),
            );
            #root::__rt::sql::__macro_internals::delete_on(&_query, _executor).await
        }

        #pool_delete_method
        #pool_insert_method
        #audit_entry_method
        #tx_delete_method
        #tx_insert_method
        #tx_save_method
    });
    parts.inherent.extend(pool_save.inherent);
    parts.pk_sc.extend(pool_save.pk_sc);
    parts
        .insert_or_ignore
        .extend(insert::emit_insert_or_ignore(cx));
    parts.soft_sc.extend(soft_delete::emit_soft_delete_methods(
        cx,
        pk_ident,
        pk_column_lit,
    ));
    let runs = delete::bulk_runs(cx);
    parts.pk_sc.extend(crud::emit_pk_reads(cx, pk_ident, &runs));
    parts.pk_sc.extend(query::emit_bulk_where(cx, &runs));
    parts.pk_sc.extend(delete::emit_truncate_destroy(cx, &runs));
    parts.pk_sc.extend(quote! {
        fn is(&self, other: &Self) -> bool {
            self.#pk_ident == other.#pk_ident
        }
    });
}

/// Refuse an `Unset` `Auto` PK as `RowNotFound`: there is no row to update.
pub(crate) fn require_pk_tokens(
    root: &TokenStream2,
    pk_ident: &syn::Ident,
    pk_is_auto: bool,
) -> TokenStream2 {
    if !pk_is_auto {
        return quote!();
    }
    quote! {
        if matches!(self.#pk_ident, #root::__rt::sql::Auto::Unset) {
            return ::core::result::Result::Err(
                #root::__rt::sql::sqlx::Error::RowNotFound.into(),
            );
        }
    }
}

/// Run `body` (of type `ret`) and put the fields `idents` back unless `keep`
/// holds for `_saved`, so a failed or no-row write leaves no stamp and no key.
pub(crate) fn restore_unless(
    idents: &[syn::Ident],
    ret: &TokenStream2,
    keep: &TokenStream2,
    body: &TokenStream2,
) -> TokenStream2 {
    if idents.is_empty() {
        return body.clone();
    }
    let prev: Vec<syn::Ident> = (0..idents.len())
        .map(|i| quote::format_ident!("__rustango_prev_{}", i))
        .collect();
    quote! {
        #( let #prev = ::core::clone::Clone::clone(&self.#idents); )*
        let _saved: #ret = async { #body }.await;
        if !(#keep) {
            #( self.#idents = #prev; )*
        }
        _saved
    }
}

/// [`restore_unless`] for a write of `rows`: on an error every row gets its
/// `idents` back.
pub(crate) fn restore_rows_on_error(
    root: &TokenStream2,
    idents: &[syn::Ident],
    body: &TokenStream2,
) -> TokenStream2 {
    if idents.is_empty() {
        return body.clone();
    }
    quote! {
        let _prev: ::std::vec::Vec<_> = rows
            .iter()
            .map(|_row| ( #( ::core::clone::Clone::clone(&_row.#idents), )* ))
            .collect();
        let _saved: ::core::result::Result<(), #root::__rt::sql::ExecError> =
            async { #body }.await;
        if _saved.is_err() {
            for (_row, _prev) in rows.iter_mut().zip(_prev) {
                ( #( _row.#idents, )* ) = _prev;
            }
        }
        _saved
    }
}
