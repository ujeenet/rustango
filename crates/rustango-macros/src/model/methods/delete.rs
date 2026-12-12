//! Row and bulk deletes, truncate.

use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn emit_pool_delete(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    // `delete_pool(&Pool)` — emitted for every model with a PK. Two
    // body shapes:
    // - non-audited: simple dispatch through `sql::delete_pool`
    // - audited: routes through `audit::delete_one_with_audit`,
    //   which opens a per-backend transaction wrapping DELETE +
    //   audit emit so the data write and audit row commit atomically.
    {
        let pk_column_lit = primary_key.map(|(_, col)| col.as_str()).unwrap_or("id");
        let pk_ident_for_pool = primary_key.map(|(ident, _)| ident);
        if let Some(pk_ident) = pk_ident_for_pool {
            if audited_fields.is_some() {
                quote! {
                    /// Delete this row on any backend, with its audit row in
                    /// the same transaction.
                    /// Keyed on the PK; global scopes do not apply.
                    ///
                    /// # Errors
                    /// As [`Self::delete`].
                    pub async fn delete(
                        &self,
                        pool: &#root::__rt::sql::Pool,
                    ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                        let _query = #root::__rt::core::DeleteQuery::by_pk(
                            <Self as #root::__rt::core::Model>::SCHEMA,
                            #pk_column_lit,
                            ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                                ::core::clone::Clone::clone(&self.#pk_ident)
                            ),
                        );
                        let _audit_entry =
                            self.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete);
                        #root::__rt::audit::delete_one_with_audit(
                            pool, &_query, &_audit_entry,
                        ).await
                    }
                }
            } else {
                quote! {
                    /// Delete the row identified by this instance's primary key
                    /// against either backend. Equivalent to [`Self::delete`] but
                    /// takes [`#root::sql::Pool`] and dispatches per backend.
                    /// Global scopes do not apply.
                    ///
                    /// # Errors
                    /// As [`Self::delete`].
                    pub async fn delete(
                        &self,
                        pool: &#root::__rt::sql::Pool,
                    ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                        self.__rustango_delete_exec(pool).await
                    }
                }
            }
        } else {
            quote!()
        }
    }
}

/// The `&Pool` bulk write bodies, audited or plain.
#[allow(clippy::struct_field_names)] // named as the emitted slots
pub(crate) struct BulkRuns {
    pub(crate) bulk_delete_run: TokenStream2,
    pub(crate) destroy_run: TokenStream2,
    pub(crate) bulk_update_run: TokenStream2,
    pub(crate) truncate_run: TokenStream2,
    pub(crate) truncate_cascade_run: TokenStream2,
}

pub(crate) fn bulk_runs(cx: &ModelCtx) -> BulkRuns {
    let ModelCtx { audited_fields, .. } = *cx;
    let root = &cx.root;
    // Bulk writers on audited models write one audit row per affected
    // row, in the write's transaction (#1747).
    let (bulk_delete_run, destroy_run, bulk_update_run, truncate_run, truncate_cascade_run) =
        if audited_fields.is_some() {
            (
                quote!(#root::__rt::audit::delete_many_with_audit::<Self>(pool, &_query, |_r: &Self| {
                _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete)
            })
            .await),
                quote!(#root::__rt::audit::delete_each_with_audit::<Self>(pool, &_queries, |_r: &Self| {
                _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete)
            })
            .await),
                quote!(#root::__rt::audit::update_many_with_audit::<Self>(pool, &_query, |_r: &Self| {
                _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Update)
            })
            .await),
                quote!(#root::__rt::audit::truncate_with_audit(
                pool,
                <Self as #root::__rt::core::Model>::SCHEMA.table,
                #root::__rt::sql::TruncateMode::Plain,
            )
            .await),
                quote!(#root::__rt::audit::truncate_with_audit(
                pool,
                <Self as #root::__rt::core::Model>::SCHEMA.table,
                #root::__rt::sql::TruncateMode::Cascade,
            )
            .await
            .map(drop)),
            )
        } else {
            (
                quote!(#root::__rt::sql::delete_pool(&_query, pool).await),
                quote!(#root::__rt::sql::__rustango_delete_all_or_none(_queries, pool).await),
                quote!(#root::__rt::sql::update_pool(&_query, pool).await),
                quote!(#root::__rt::sql::truncate(<Self as #root::__rt::core::Model>::SCHEMA, pool).await),
                quote!(#root::__rt::sql::truncate_cascade(<Self as #root::__rt::core::Model>::SCHEMA, pool).await),
            )
        };
    BulkRuns {
        bulk_delete_run,
        destroy_run,
        bulk_update_run,
        truncate_run,
        truncate_cascade_run,
    }
}

/// `truncate`, `truncate_cascade`, `destroy` (`PkShortcuts`).
pub(crate) fn emit_truncate_destroy(cx: &ModelCtx, runs: &BulkRuns) -> TokenStream2 {
    let root = &cx.root;
    let BulkRuns {
        destroy_run,
        truncate_run,
        truncate_cascade_run,
        ..
    } = runs;
    quote! {
        async fn truncate(
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            #truncate_run
        }

        async fn truncate_cascade(
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
            #truncate_cascade_run
        }

        // The keys are read before the future, so it stays `Send`.
        fn destroy<V>(
            pks: impl ::core::iter::IntoIterator<Item = V>,
            pool: &#root::__rt::sql::Pool,
        ) -> impl ::core::future::Future<
            Output = ::core::result::Result<u64, #root::__rt::sql::ExecError>,
        > + ::core::marker::Send
        where
            V: ::core::convert::Into<#root::__rt::core::SqlValue>,
        {
            let _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                pks.into_iter().map(::core::convert::Into::into).collect();
            async move {
                if _values.is_empty() {
                    return ::core::result::Result::Ok(0);
                }
                let _pk = <Self as #root::__rt::core::Model>::SCHEMA
                    .primary_key()
                    .ok_or_else(|| {
                        #root::__rt::sql::ExecError::Sql(#root::__rt::sql::SqlError::MissingPrimaryKey)
                    })?;
                // One statement per `IN` list the dialect can bind, all or none.
                let mut _queries = ::std::vec::Vec::new();
                for _keys in #root::__rt::sql::__rustango_in_batches::<Self>(_values, pool)? {
                    _queries.push(
                        #root::__rt::query::QuerySet::<Self>::default()
                            .filter_op(
                                _pk.name,
                                #root::__rt::core::Op::In,
                                #root::__rt::core::SqlValue::List(_keys),
                            )
                            .compile_delete()?,
                    );
                }
                #destroy_run
            }
        }
    }
}
