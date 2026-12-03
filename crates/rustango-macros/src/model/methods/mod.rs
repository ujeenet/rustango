//! The inherent `impl Model { ... }` block: one emitter per method family.

mod aggregate;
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
use crate::model::relations::{
    fk_pk_access_impl_tokens, load_related_impl_my_tokens, load_related_impl_sqlite_tokens,
    load_related_impl_tokens,
};
use crate::rustango_root;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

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
    let extra_manager_fns = query::emit_manager_fns(cx);
    let insert_method = insert::emit_insert(cx);
    let bulk_insert_method = bulk::emit_bulk_insert(cx);
    let bulk_upsert_pool_method = bulk::emit_bulk_upsert(cx);
    let bulk_update_method = bulk::emit_bulk_update(cx);
    let save_method = save::emit_save(cx);
    let pk_methods = emit_pk_methods(cx);
    let pk_value_helper = pk::emit_pk_value_helper(cx);
    let aliased_row_helper = fk::emit_aliased_row_helper(cx);
    let aliased_row_helper_my = fk::emit_aliased_row_helper_my(cx);
    let aliased_row_helper_sqlite = fk::emit_aliased_row_helper_sqlite(cx);
    let load_related_impl = load_related_impl_tokens(struct_name, &fields.fk_relations);
    let load_related_impl_my = load_related_impl_my_tokens(struct_name, &fields.fk_relations);
    let load_related_impl_sqlite =
        load_related_impl_sqlite_tokens(struct_name, &fields.fk_relations);
    let has_pk_value_impl = pk::emit_has_pk_value_impl(cx);
    let fk_pk_access_impl = fk_pk_access_impl_tokens(struct_name, &fields.fk_relations);
    let assign_auto_pk_pool_impl = pk::emit_assign_auto_pk_pool_impl(cx);

    quote! {
        impl #struct_name {
            /// Start a new `QuerySet` over this model.
            #[must_use]
            pub fn objects() -> #root::__rt::query::QuerySet<#struct_name> {
                #root::__rt::query::QuerySet::new()
            }

            /// Eloquent-shape alias of [`Self::objects`]. Returns
            /// a fresh `QuerySet<Self>` ready for `.filter()` /
            /// `.where_()` / etc. Matches Laravel muscle-memory:
            ///
            /// ```ignore
            /// // Eloquent:    Post::query()->where('published', true)
            /// // rustango:    Post::query().filter("published", true)
            /// //         or:  Post::objects().filter("published", true)
            /// ```
            ///
            /// Both names point at the same underlying constructor;
            /// neither is preferred.
            #[must_use]
            pub fn query() -> #root::__rt::query::QuerySet<#struct_name> {
                #root::__rt::query::QuerySet::new()
            }

            #( #extra_manager_fns )*

            #insert_method

            #bulk_insert_method

            #bulk_upsert_pool_method

            #bulk_update_method

            #save_method

            #pk_methods

            #pk_value_helper

            #aliased_row_helper

            #column_consts
        }

        #aliased_row_helper_my

        #aliased_row_helper_sqlite

        #load_related_impl

        #load_related_impl_my

        #load_related_impl_sqlite

        #has_pk_value_impl

        #fk_pk_access_impl

        #assign_auto_pk_pool_impl
    }
}

fn emit_pk_methods(cx: &ModelCtx) -> Option<TokenStream2> {
    let ModelCtx { primary_key, .. } = *cx;
    let root = &cx.root;
    let pool_delete_method = delete::emit_pool_delete(cx);
    let pool_insert_method = insert::emit_pool_insert(cx);
    let audit_entry_method = audit::emit_audit_entry(cx);
    let pool_save_method = save::emit_pool_save(cx);
    let refresh_replicate_methods = emit_pk_shortcuts(cx);
    let tx_delete_method = tx::emit_tx_delete(cx);
    let tx_insert_method = tx::emit_tx_insert(cx);
    let tx_save_method = tx::emit_tx_save(cx);
    primary_key.map(|(pk_ident, pk_column)| {
        let pk_column_lit = pk_column.as_str();
        let refuse_delete = cx.refuse("delete_on");
        let soft_delete_methods =
            soft_delete::emit_soft_delete_methods(cx, pk_ident, pk_column_lit);
        quote! {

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
                #root::__rt::sql::__macro_internals::delete_on(_executor, &_query).await
            }

            #pool_delete_method
            #pool_insert_method
            #audit_entry_method
            #pool_save_method
            #refresh_replicate_methods
            #tx_delete_method
            #tx_insert_method
            #tx_save_method
            #soft_delete_methods

            /// Returns `true` when `other` represents the same DB
            /// row as `self` — i.e. their primary keys compare
            /// equal. Eloquent `$model->is($other)` parity.
            ///
            /// Because both arguments are typed `&Self`, the
            /// model/table check is automatic — `Post::is` cannot
            /// be invoked against a `Comment` at compile time. Only
            /// the PK has to be compared at runtime.
            pub fn is(&self, other: &Self) -> bool {
                self.#pk_ident == other.#pk_ident
            }

            /// Inverse of [`Self::is`]. Eloquent `$model->isNot($other)`
            /// parity.
            pub fn is_not(&self, other: &Self) -> bool {
                self.#pk_ident != other.#pk_ident
            }

            /// Returns this row's primary-key value as an
            /// [`#root::core::SqlValue`]. Eloquent
            /// `$model->getKey()` parity.
            ///
            /// Useful when you need to thread the PK through a
            /// generic `Into<SqlValue>`-bound API without knowing the
            /// concrete PK type (`i64` vs `Uuid` vs `String`).
            #[must_use]
            pub fn get_key(&self) -> #root::__rt::core::SqlValue {
                ::core::convert::Into::into(::core::clone::Clone::clone(&self.#pk_ident))
            }

        }
    })
}

//
// `replicate(&self)` — Eloquent-style clone-as-insertable. Copies
// every field from `self`; resets the PK to `Auto::Unset` when
// `pk_is_auto` so the next `save_pool` / `insert_pool` allocates
// a fresh autoincrement value. Non-Auto PKs preserve the source
// PK — the caller must overwrite before insert. Pure-Rust, no
// I/O, no dialect surface.
fn emit_pk_shortcuts(cx: &ModelCtx) -> TokenStream2 {
    let Some((pk_ident, _)) = cx.primary_key else {
        return quote!();
    };
    let runs = delete::bulk_runs(cx);
    let agg = aggregate::emit_aggregates(cx);
    let mut out = crud::emit_refresh(cx, pk_ident, &runs);
    out.extend(crud::emit_fresh_replicate(cx, pk_ident, &agg));
    out.extend(query::emit_pluck_chunk(cx));
    out.extend(delete::emit_truncate_destroy(cx, &runs));
    out.extend(query::emit_where_basic(cx));
    out.extend(query::emit_where_dates_text(cx));
    out.extend(query::emit_where_compare(cx));
    out.extend(query::emit_paging_bulk_where(cx, &runs));
    out.extend(query::emit_between_exists(cx, &agg));
    out.extend(crud::emit_find(cx, pk_ident));
    out.extend(crud::emit_find_or(cx));
    out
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

/// Run `body` (of type `ret`) and put the `auto_now` fields back unless
/// `keep` holds for `_saved`, so a failed or no-row write keeps the old stamp.
pub(crate) fn restore_auto_now_unless(
    idents: &[syn::Ident],
    ret: &TokenStream2,
    keep: &TokenStream2,
    body: &TokenStream2,
) -> TokenStream2 {
    if idents.is_empty() {
        return body.clone();
    }
    let prev: Vec<syn::Ident> = (0..idents.len())
        .map(|i| quote::format_ident!("__rustango_auto_now_prev_{}", i))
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
