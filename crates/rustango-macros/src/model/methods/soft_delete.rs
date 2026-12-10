//! The `SoftDeleteShortcuts` bodies for `#[rustango(soft_delete)]` models.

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
            async fn soft_delete_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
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

            async fn restore_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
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

            async fn soft_delete(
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

            async fn restore(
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

            async fn force_delete(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                Self::delete(self, pool).await
            }

            fn trashed(&self) -> bool {
                ::core::option::Option::is_some(&self.#sd_field_ident)
            }

        }
    } else {
        quote!()
    }
}
