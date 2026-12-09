//! `soft_delete` / `restore` for `#[rustango(soft_delete)]` models.

use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

// Builds `_audit_entry`; `written` is the soft-delete column's new
// value, recorded in place of the stale `self` field.
pub(crate) fn make_entry(
    cx: &ModelCtx,
    op_path: &TokenStream2,
    written: Option<TokenStream2>,
) -> TokenStream2 {
    let ModelCtx { fields, .. } = *cx;
    if let (Some(v), Some(col)) = (written, fields.soft_delete_column.as_deref()) {
        quote! {
            let mut _audit_entry = self.__rustango_audit_entry(#op_path);
            _audit_entry.set_tracked(#col, #v);
        }
    } else {
        quote!(let _audit_entry = self.__rustango_audit_entry(#op_path);)
    }
}

// `&Pool` update runner for soft_delete / restore: one tx with the
// audit row when audited, a plain UPDATE otherwise.
pub(crate) fn make_pool_update(
    cx: &ModelCtx,
    op_path: &TokenStream2,
    written: TokenStream2,
) -> TokenStream2 {
    let ModelCtx { audited_fields, .. } = *cx;
    let root = &cx.root;
    if audited_fields.is_some() {
        let entry = make_entry(cx, op_path, Some(written));
        quote! {
            #entry
            #root::__rt::audit::save_one_with_audit(pool, &_query, &_audit_entry).await
        }
    } else {
        quote!(#root::__rt::sql::update_pool(&_query, pool).await)
    }
}

pub(crate) fn pool_softdelete_run(cx: &ModelCtx) -> TokenStream2 {
    let root = &cx.root;
    let soft_deleted_json = quote!(#root::__rt::serde_json::to_value(&_now)
        .unwrap_or(#root::__rt::serde_json::Value::Null));
    make_pool_update(
        cx,
        &quote!(#root::__rt::audit::AuditOp::SoftDelete),
        soft_deleted_json,
    )
}

pub(crate) fn pool_restore_run(cx: &ModelCtx) -> TokenStream2 {
    let root = &cx.root;
    let restored_json = quote!(#root::__rt::serde_json::Value::Null);
    make_pool_update(
        cx,
        &quote!(#root::__rt::audit::AuditOp::Restore),
        restored_json,
    )
}

pub(crate) fn emit_soft_delete_methods(
    cx: &ModelCtx,
    pk_ident: &syn::Ident,
    pk_column_lit: &str,
) -> TokenStream2 {
    let ModelCtx { fields, .. } = *cx;
    let root = &cx.root;
    let pool_softdelete_run = pool_softdelete_run(cx);
    let pool_restore_run = pool_restore_run(cx);
    // Optional `soft_delete_on` / `restore_on` companions when the
    // model has a `#[rustango(soft_delete)]` column. They land
    // alongside the regular `delete_on` so callers have both
    // options — a hard delete (audit-tracked as a real DELETE) and
    // a logical delete (audit-tracked as an UPDATE setting the
    // deleted_at column to NOW()).
    if let Some(col) = fields.soft_delete_column.as_deref() {
        let col_lit = col;
        let sd_field_ident = fields
            .soft_delete_field_ident
            .clone()
            .expect("soft_delete_column without ident");
        let refuse_soft_delete = cx.refuse("soft_delete_on");
        let refuse_restore = cx.refuse("restore_on");
        // `self` takes the written value, so a later `save` keeps it.
        let mark_deleted = quote! {
            if _n > 0 {
                self.#sd_field_ident = ::core::option::Option::Some(_now);
            }
        };
        let mark_restored = quote! {
            if _n > 0 {
                self.#sd_field_ident = ::core::option::Option::None;
            }
        };
        quote! {
            /// Soft-delete this row on any [`#root::sql::SqlExecutor`]: set
            /// its `#[rustango(soft_delete)]` column to now. An audited
            /// model refuses it: use [`Self::soft_delete`].
            ///
            /// # Errors
            /// As [`Self::delete`].
            pub async fn soft_delete_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #refuse_soft_delete
                let _now = #root::__rt::sql::__macro_internals::now_micros();
                let _query = #root::__rt::soft_delete::__mark_query(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    #col_lit,
                    #pk_column_lit,
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#pk_ident)
                    ),
                    ::core::option::Option::Some(_now),
                );
                let _n = #root::__rt::sql::__macro_internals::update_on(&_query, _executor).await?;
                #mark_deleted
                ::core::result::Result::Ok(_n)
            }

            /// Inverse of [`Self::soft_delete_on`]: clear the soft-delete
            /// column. An audited model refuses it: use [`Self::restore`].
            ///
            /// # Errors
            /// As [`Self::delete`].
            pub async fn restore_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #refuse_restore
                let _query = #root::__rt::soft_delete::__mark_query(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    #col_lit,
                    #pk_column_lit,
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#pk_ident)
                    ),
                    ::core::option::Option::None,
                );
                let _n = #root::__rt::sql::__macro_internals::update_on(&_query, _executor).await?;
                #mark_restored
                ::core::result::Result::Ok(_n)
            }

            /// Soft-delete this row on any backend. Eloquent `Model::delete()` semantics on
            /// soft-delete-enabled models (closes #821 partial).
            ///
            /// Sets the `#[rustango(soft_delete)]` column to
            /// `NOW()` on every backend. Query helpers
            /// (`QuerySet::active()` / `only_trashed()`,
            /// `soft_delete::active_filter` /
            /// `compose_with_active`) filter trashed rows out by
            /// reading `IS NULL` on the same column. Keyed on the PK;
            /// global scopes do not apply. When a row changed, `self`
            /// takes the stamp too, so a later `save` keeps it.
            ///
            /// # Errors
            /// As [`#root::sql::update_pool`].
            pub async fn soft_delete(
                &mut self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _now = #root::__rt::sql::__macro_internals::now_micros();
                let _query = #root::__rt::soft_delete::__mark_query(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    #col_lit,
                    #pk_column_lit,
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#pk_ident)
                    ),
                    ::core::option::Option::Some(_now),
                );
                let _n = { #pool_softdelete_run }?;
                #mark_deleted
                ::core::result::Result::Ok(_n)
            }

            /// Tri-dialect counterpart of [`Self::restore_on`].
            /// Clears the `#[rustango(soft_delete)]` column back
            /// to `NULL`, marking the row live again. Eloquent
            /// `Model::restore()` parity. Keyed on the PK; global
            /// scopes do not apply. When a row changed, `self` is
            /// cleared too.
            ///
            /// # Errors
            /// As [`#root::sql::update_pool`].
            pub async fn restore(
                &mut self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _query = #root::__rt::soft_delete::__mark_query(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    #col_lit,
                    #pk_column_lit,
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#pk_ident)
                    ),
                    ::core::option::Option::None,
                );
                let _n = { #pool_restore_run }?;
                #mark_restored
                ::core::result::Result::Ok(_n)
            }

            /// Hard-delete this row, ignoring the soft-delete
            /// column. Eloquent `Model::forceDelete()` parity —
            /// the escape hatch when you need to actually purge
            /// data (GDPR, fixture cleanup, etc.).
            ///
            /// Equivalent to [`Self::delete_pool`] (the framework's
            /// non-soft delete) — exposed under the Eloquent name
            /// for muscle-memory + so soft-delete-enabled models
            /// have all three operations (soft / restore / force)
            /// in one place.
            ///
            /// # Errors
            /// As [`Self::delete_pool`].
            pub async fn force_delete(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                Self::delete(self, pool).await
            }

            /// Returns `true` when this row is soft-deleted (its
            /// `#[rustango(soft_delete)]` column is currently
            /// set — Eloquent `$model->trashed()` parity).
            ///
            /// Pure in-memory predicate over `&self`; does not
            /// hit the database. Useful in admin/template code
            /// like `{% if post.trashed() %}…{% endif %}` and in
            /// guard clauses on restore/force-delete flows.
            pub fn trashed(&self) -> bool {
                ::core::option::Option::is_some(&self.#sd_field_ident)
            }

            /// Fetch every row whose `#[rustango(soft_delete)]`
            /// column is `NULL` (a.k.a. the live, non-trashed
            /// rows). Eloquent's default `Model::all()` behavior on
            /// a soft-delete model (Eloquent auto-scopes trashed
            /// rows out; rustango doesn't have auto-scoping yet —
            /// see issue #820 — so this is the explicit shortcut).
            ///
            /// One-liner over `QuerySet::<Self>::default()
            /// .active().fetch(pool)`. Closes #821 partial.
            ///
            /// # Errors
            /// As [`#root::sql::FetcherPool::fetch`].
            pub async fn active(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .active()
                    .fetch(pool)
                    .await
            }

            /// Fetch ONLY soft-deleted rows. Eloquent
            /// `Model::onlyTrashed()->get()` parity — drives the
            /// admin "Trash" page, restore flows, GDPR purge
            /// scans, etc.
            ///
            /// One-liner over `QuerySet::<Self>::default()
            /// .only_trashed().fetch(pool)`. Closes #821
            /// partial.
            ///
            /// # Errors
            /// As [`#root::sql::FetcherPool::fetch`].
            pub async fn only_trashed(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .only_trashed()
                    .fetch(pool)
                    .await
            }

            /// Fetch every row, both live and soft-deleted.
            /// Eloquent `Model::withTrashed()->get()` parity.
            ///
            /// Today every queryset already includes trashed rows
            /// (rustango has no global-scope tracking yet — issue
            /// #820), so this is functionally equivalent to
            /// [`Self::all`]. Exposed as a named shortcut so
            /// soft-delete-aware code reads `Model::with_trashed_pool`
            /// rather than `Model::all_pool` — keeps intent visible
            /// in callers and stays correct when auto-scoping lands.
            ///
            /// Closes #821 partial.
            ///
            /// # Errors
            /// As [`#root::sql::FetcherPool::fetch`].
            pub async fn with_trashed(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .with_trashed()
                    .fetch(pool)
                    .await
            }

        }
    } else {
        quote!()
    }
}
