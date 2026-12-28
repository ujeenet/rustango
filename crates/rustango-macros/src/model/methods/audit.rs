//! The audit entry builder shared by every audited write.

use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn emit_audit_entry(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    // The tracked (column, JSON value) pairs, spliced only into
    // `__rustango_audit_pairs`. Empty when the model isn't audited.
    let audit_pair_tokens: Vec<TokenStream2> = audited_fields
        .map(|tracked| {
            tracked
                .iter()
                .map(|c| {
                    let column_lit = c.column.as_str();
                    let ident = &c.ident;
                    quote! {
                        (
                            #column_lit,
                            #root::__rt::core::__json_value(&self.#ident),
                        )
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let audit_pk_to_string = if let Some((pk_ident, _)) = primary_key {
        if fields.pk_is_auto {
            quote!(self.#pk_ident.get().map(|v| ::std::format!("{}", v)).unwrap_or_default())
        } else {
            quote!(::std::format!("{}", &self.#pk_ident))
        }
    } else {
        quote!(::std::string::String::new())
    };
    // `__rustango_audit_entry`: the one place a snapshot `PendingEntry`
    // is built, so every audited write path records the same shape.
    let delete_audited_body = if primary_key.is_some() {
        quote! {
            ::std::boxed::Box::pin(#root::__rt::audit::delete_many_with_audit::<Self>(
                pool,
                query,
                |_r: &Self| _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete),
            ))
        }
    } else {
        quote! {
            let _ = (pool, query);
            ::std::boxed::Box::pin(async {
                ::core::result::Result::Err(#root::__rt::sql::ExecError::__missing_primary_key(<Self as #root::__rt::core::Model>::SCHEMA.table))
            })
        }
    };
    let cascade_audited_body = if primary_key.is_some() {
        quote! {
            ::std::boxed::Box::pin(#root::__rt::audit::cascade_rows::<Self>(
                tx,
                <Self as #root::__rt::core::Model>::SCHEMA,
                rows,
                |_r: &Self| _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete),
            ))
        }
    } else {
        quote! {
            let _ = (tx, rows);
            ::std::boxed::Box::pin(async {
                ::core::result::Result::Err(#root::__rt::sql::ExecError::__missing_primary_key(<Self as #root::__rt::core::Model>::SCHEMA.table))
            })
        }
    };
    let update_audited_body = if primary_key.is_some() {
        quote! {
            ::std::boxed::Box::pin(#root::__rt::audit::update_many_with_audit::<Self>(
                pool,
                query,
                move |_r: &Self| _r.__rustango_audit_entry(op),
            ))
        }
    } else {
        quote! {
            let _ = (pool, query, op);
            ::std::boxed::Box::pin(async {
                ::core::result::Result::Err(#root::__rt::sql::ExecError::__missing_primary_key(<Self as #root::__rt::core::Model>::SCHEMA.table))
            })
        }
    };
    if audited_fields.is_some() {
        let pairs = audit_pair_tokens.iter();
        let pk_str = audit_pk_to_string.clone();
        quote! {
            /// This row's tracked `(column, value)` pairs.
            #[doc(hidden)]
            pub fn __rustango_audit_pairs(
                &self,
            ) -> ::std::vec::Vec<(&'static str, #root::__rt::serde_json::Value)> {
                ::std::vec![ #( #pairs ),* ]
            }

            /// This row's audit PK.
            #[doc(hidden)]
            pub fn __rustango_audit_pk(&self) -> ::std::string::String {
                #pk_str
            }

            /// Snapshot audit entry for `operation` on this row.
            #[doc(hidden)]
            pub fn __rustango_audit_entry(
                &self,
                operation: #root::__rt::audit::AuditOp,
            ) -> #root::__rt::audit::PendingEntry {
                #root::__rt::audit::PendingEntry::new(
                    <Self as #root::__rt::core::Model>::SCHEMA.table,
                    self.__rustango_audit_pk(),
                    operation,
                    #root::__rt::audit::current_source(),
                    #root::__rt::audit::snapshot_changes(&self.__rustango_audit_pairs()),
                )
            }

            /// Audited bulk `UPDATE`, behind `Model::__rustango_audited_update`.
            #[doc(hidden)]
            pub fn __rustango_update_audited<'a>(
                pool: &'a #root::__rt::sql::Pool,
                query: &'a #root::__rt::core::UpdateQuery,
                op: #root::__rt::audit::AuditOp,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<u64, #root::__rt::sql::ExecError>,
                > + ::core::marker::Send + 'a,
            >> {
                #update_audited_body
            }

            /// Audited `create` entry for a new row, behind `Model::__rustango_audited_create`.
            #[doc(hidden)]
            pub fn __rustango_create_audited<'a, 't>(
                tx: &'a mut #root::__rt::sql::PoolTx<'t>,
                pk: #root::__rt::core::SqlValue,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
                > + ::core::marker::Send + 'a,
            >> {
                ::std::boxed::Box::pin(#root::__rt::audit::record_create::<Self>(
                    tx,
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    pk,
                    |_r: &Self| _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Create),
                ))
            }

            /// Audited one-row `update` entry, behind `Model::__rustango_audited_update_record`.
            #[doc(hidden)]
            pub fn __rustango_update_record_audited<'a, 't>(
                tx: &'a mut #root::__rt::sql::PoolTx<'t>,
                pk: #root::__rt::core::SqlValue,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
                > + ::core::marker::Send + 'a,
            >> {
                ::std::boxed::Box::pin(#root::__rt::audit::record_update::<Self>(
                    tx,
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    pk,
                    |_r: &Self| _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Update),
                ))
            }

            /// The entry of a returned row, behind `Model::__rustango_audited_row`.
            #[doc(hidden)]
            pub fn __rustango_row_audited(
                row: &#root::__rt::sql::InsertReturningPool,
                op: #root::__rt::audit::AuditOp,
            ) -> ::core::option::Option<
                ::core::result::Result<#root::__rt::audit::PendingEntry, #root::__rt::sql::ExecError>,
            > {
                #root::__rt::audit::entry_of_row::<Self>(row, |_r: &Self| _r.__rustango_audit_entry(op))
            }

            /// Rows an FK cascade will delete, behind `Model::__rustango_audited_cascade`.
            #[doc(hidden)]
            pub fn __rustango_cascade_audited<'a, 't>(
                tx: &'a mut #root::__rt::sql::PoolTx<'t>,
                rows: #root::__rt::core::WhereExpr,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<
                        ::std::vec::Vec<(#root::__rt::core::SqlValue, #root::__rt::audit::PendingEntry)>,
                        #root::__rt::sql::ExecError,
                    >,
                > + ::core::marker::Send + 'a,
            >> {
                #cascade_audited_body
            }

            /// Audited bulk `DELETE`, behind `Model::__rustango_audited_delete`.
            #[doc(hidden)]
            pub fn __rustango_delete_audited<'a>(
                pool: &'a #root::__rt::sql::Pool,
                query: &'a #root::__rt::core::DeleteQuery,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<u64, #root::__rt::sql::ExecError>,
                > + ::core::marker::Send + 'a,
            >> {
                #delete_audited_body
            }
        }
    } else {
        quote!()
    }
}
