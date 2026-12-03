//! The `_tx` methods on an open `PoolTx`.

use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

// `_tx` family: the shared `__rustango_*_exec` bodies on an open
// `PoolTx`; an audited model writes its snapshot entry in the same tx.
pub(crate) fn tx_emit(cx: &ModelCtx, op: &TokenStream2) -> TokenStream2 {
    let ModelCtx {
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    if audited_fields.is_some() && primary_key.is_some() {
        quote! {
            #root::__rt::audit::__emit_many_tx(
                tx,
                &[self.__rustango_audit_entry(#root::__rt::audit::AuditOp::#op)],
            )
            .await?;
        }
    } else {
        quote!()
    }
}

pub(crate) fn emit_tx_insert(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    {
        let self_ref = if fields.has_auto {
            quote!(&mut self)
        } else {
            quote!(&self)
        };
        let emit = tx_emit(cx, &quote!(Create));
        let refuse_pkless = if audited_fields.is_some() && primary_key.is_none() {
            quote! {
                return ::core::result::Result::Err(#root::__rt::sql::ExecError::MissingPrimaryKey {
                    table: <Self as #root::__rt::core::Model>::SCHEMA.table,
                });
            }
        } else {
            quote!()
        };
        quote! {
            /// Insert this row inside an open transaction; an audited model
            /// writes its audit row there too.
            ///
            /// # Errors
            /// As [`Self::insert`].
            #[allow(unreachable_code)]
            pub async fn insert_tx(
                #self_ref,
                tx: &mut #root::__rt::sql::PoolTx<'_>,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_pkless
                self.__rustango_insert_exec(&mut *tx).await?;
                #emit
                ::core::result::Result::Ok(())
            }
        }
    }
}

pub(crate) fn emit_tx_save(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        primary_key,
        ..
    } = *cx;
    let root = &cx.root;
    if let Some((pk_ident, _)) = primary_key {
        let emit_create = tx_emit(cx, &quote!(Create));
        let emit_update = tx_emit(cx, &quote!(Update));
        let was_unset = if fields.pk_is_auto {
            quote!(matches!(self.#pk_ident, #root::__rt::sql::Auto::Unset))
        } else {
            quote!(false)
        };
        quote! {
            /// Save this row inside an open transaction; an audited model
            /// writes its audit row there too.
            ///
            /// # Errors
            /// As [`Self::save`].
            pub async fn save_tx(
                &mut self,
                tx: &mut #root::__rt::sql::PoolTx<'_>,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _was_unset = #was_unset;
                let _n = self.__rustango_save_exec(&mut *tx).await?;
                if _n > 0 {
                    if _was_unset {
                        #emit_create
                    } else {
                        #emit_update
                    }
                }
                ::core::result::Result::Ok(_n)
            }
        }
    } else {
        quote!()
    }
}

pub(crate) fn emit_tx_delete(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx { primary_key, .. } = *cx;
    let root = &cx.root;
    if primary_key.is_some() {
        let emit = tx_emit(cx, &quote!(Delete));
        quote! {
            /// Delete this row inside an open transaction; an audited model
            /// writes its audit row there too.
            ///
            /// # Errors
            /// As [`Self::delete`].
            pub async fn delete_tx(
                &self,
                tx: &mut #root::__rt::sql::PoolTx<'_>,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _n = self.__rustango_delete_exec(&mut *tx).await?;
                if _n > 0 {
                    #emit
                }
                ::core::result::Result::Ok(_n)
            }
        }
    } else {
        quote!()
    }
}
