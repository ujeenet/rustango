//! Bulk insert, upsert and update.

use crate::model::methods::{restore_rows_on_error, ModelCtx};
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

/// `bulk_insert` / `bulk_insert_on` (shortcut trait) and their inherent exec.
pub(crate) fn emit_bulk_insert(cx: &ModelCtx) -> (TokenStream2, TokenStream2) {
    let ModelCtx {
        fields,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    // `bulk_insert(&Pool)`: audited models write their rows and one
    // `Create` entry each in one transaction.
    let auto_idents = fields.auto_idents();
    let bulk_pool_body = if audited_fields.is_some() {
        let write = quote! {
            let mut _tx = #root::__rt::sql::__macro_internals::write_tx(pool).await?;
            Self::__rustango_bulk_insert_exec(rows, &mut *_tx).await?;
            // MySQL has no RETURNING: a database-filled PK stays unset.
            if rows.iter().any(|_row| _row.__rustango_audit_pk().is_empty()) {
                return ::core::result::Result::Err(#root::__rt::sql::ExecError::__audit_unsupported(
                    <Self as #root::__rt::core::Model>::SCHEMA.table,
                    "MySQL has no RETURNING to read the written rows",
                ));
            }
            let _entries: ::std::vec::Vec<#root::__rt::audit::PendingEntry> = rows
                .iter()
                .map(|_row| _row.__rustango_audit_entry(#root::__rt::audit::AuditOp::Create))
                .collect();
            #root::__rt::audit::__emit_many_tx(&mut _tx, &_entries).await?;
            _tx.commit().await?;
            ::core::result::Result::Ok(())
        };
        // A failed audit entry or COMMIT rolls the rows back.
        restore_rows_on_error(root, &auto_idents, &write)
    } else {
        quote!(Self::__rustango_bulk_insert_exec(rows, pool).await)
    };
    let refuse_bulk = cx.refuse("bulk_insert_on");
    let shortcuts = quote! {
        async fn bulk_insert(
            rows: &mut [Self],
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
            #bulk_pool_body
        }

        async fn bulk_insert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
            rows: &mut [Self],
            _executor: _E,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
            #refuse_bulk
            Self::__rustango_bulk_insert_exec(rows, _executor).await
        }
    };
    let inherent = if fields.has_auto {
        let cols_no_auto = &fields.bulk_columns_no_auto;
        let cols_all = &fields.bulk_columns_all;
        let pushes_no_auto = &fields.bulk_pushes_no_auto;
        let pushes_all = &fields.bulk_pushes_all;
        let returning_cols = &fields.returning_cols;
        let uniformity = &fields.bulk_auto_uniformity;
        let fill_in_place = &fields.bulk_fill_in_place;
        // The DB-filled `Auto` picks the path; Rust-filled ones fill per row.
        let first_auto_ident = fields
            .first_db_auto
            .as_ref()
            .map(|(ident, _)| ident)
            .or(fields.first_auto_ident.as_ref())
            .expect("has_auto implies first_auto_ident is Some");
        let exec_body = restore_rows_on_error(
            root,
            &auto_idents,
            &quote! {
                for _row in rows.iter_mut() {
                    #( #fill_in_place )*
                }
                let (_columns, _all_rows) = Self::__rustango_bulk_rows(rows)?;
                let _query = #root::__rt::core::BulkInsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    _columns,
                    _all_rows,
                )
                .returning(::std::vec![ #( #returning_cols ),* ]);
                let _returned =
                    #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_query, _executor).await?;
                if _returned.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                if _returned.len() != rows.len() {
                    return ::core::result::Result::Err(#root::__rt::sql::ExecError::Sql(
                        #root::__rt::sql::SqlError::__bulk_insert_returning_mismatch(
                            rows.len(),
                            _returned.len(),
                        ),
                    ));
                }
                for (_row, _row_mut) in _returned.into_iter().zip(rows.iter_mut()) {
                    #root::__rt::sql::apply_auto_pk(_row, _row_mut)?;
                }
                ::core::result::Result::Ok(())
            },
        );
        quote! {
            #[doc(hidden)]
            pub async fn __rustango_bulk_insert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &mut [Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                #exec_body
            }

            /// Columns and per-row values for every bulk write. A database-filled
            /// `Auto` is left out when every row leaves it `Unset`, written when
            /// every row sets it; a mix is `BulkAutoMixed`.
            #[doc(hidden)]
            pub fn __rustango_bulk_rows(
                rows: &[Self],
            ) -> ::core::result::Result<
                (
                    ::std::vec::Vec<&'static str>,
                    ::std::vec::Vec<::std::vec::Vec<#root::__rt::core::SqlValue>>,
                ),
                #root::__rt::sql::ExecError,
            > {
                let _first_unset = match rows.first() {
                    ::core::option::Option::Some(_r) => {
                        matches!(_r.#first_auto_ident, #root::__rt::sql::Auto::Unset)
                    }
                    ::core::option::Option::None => true,
                };
                #( #uniformity )*
                let mut _all_rows: ::std::vec::Vec<
                    ::std::vec::Vec<#root::__rt::core::SqlValue>,
                > = ::std::vec::Vec::with_capacity(rows.len());
                let _columns: ::std::vec::Vec<&'static str> = if _first_unset {
                    for _row in rows.iter() {
                        let mut _row_vals: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                            ::std::vec::Vec::new();
                        #( #pushes_no_auto )*
                        _all_rows.push(_row_vals);
                    }
                    ::std::vec![ #( #cols_no_auto ),* ]
                } else {
                    for _row in rows.iter() {
                        let mut _row_vals: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                            ::std::vec::Vec::new();
                        #( #pushes_all )*
                        _all_rows.push(_row_vals);
                    }
                    ::std::vec![ #( #cols_all ),* ]
                };
                ::core::result::Result::Ok((_columns, _all_rows))
            }
        }
    } else {
        let cols_all = &fields.bulk_columns_all;
        let pushes_all = &fields.bulk_pushes_all;
        quote! {
            #[doc(hidden)]
            pub async fn __rustango_bulk_insert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &[Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                let (_columns, _all_rows) = Self::__rustango_bulk_rows(rows)?;
                let _query = #root::__rt::core::BulkInsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    _columns,
                    _all_rows,
                );
                #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_query, _executor)
                    .await
                    .map(drop)
            }

            /// Columns and per-row values for every bulk write.
            #[doc(hidden)]
            pub fn __rustango_bulk_rows(
                rows: &[Self],
            ) -> ::core::result::Result<
                (
                    ::std::vec::Vec<&'static str>,
                    ::std::vec::Vec<::std::vec::Vec<#root::__rt::core::SqlValue>>,
                ),
                #root::__rt::sql::ExecError,
            > {
                let mut _all_rows: ::std::vec::Vec<
                    ::std::vec::Vec<#root::__rt::core::SqlValue>,
                > = ::std::vec::Vec::with_capacity(rows.len());
                for _row in rows.iter() {
                    let mut _row_vals: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                        ::std::vec::Vec::new();
                    #( #pushes_all )*
                    _all_rows.push(_row_vals);
                }
                ::core::result::Result::Ok((::std::vec![ #( #cols_all ),* ], _all_rows))
            }
        }
    };
    (inherent, shortcuts)
}

/// `bulk_upsert` / `bulk_insert_or_ignore` and `_on` (shortcut trait), and
/// their inherent query builders.
pub(crate) fn emit_bulk_upsert(cx: &ModelCtx) -> (TokenStream2, TokenStream2) {
    let ModelCtx {
        fields,
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    // Tri-dialect `bulk_upsert`. Always emitted
    // (no postgres-feature gate); routes through the existing
    // `bulk_insert_pool` + per-dialect conflict writer. Its columns come
    // from `__rustango_bulk_rows`, as `bulk_insert`'s do.
    // Audited models audit each written row; MySQL, with no RETURNING,
    // is refused there.
    let run_conflict_bulk_insert = match (audited_fields.is_some(), primary_key.is_some()) {
        (false, _) => quote!(#root::__rt::sql::bulk_insert_pool(&_query, pool).await),
        (true, true) => quote! {
            #root::__rt::audit::bulk_insert_with_audit::<Self>(pool, &_query, |_r: &Self, _op| {
                _r.__rustango_audit_entry(_op)
            })
            .await
        },
        (true, false) => quote! {
            ::core::result::Result::Err(#root::__rt::sql::ExecError::__missing_primary_key(
                <Self as #root::__rt::core::Model>::SCHEMA.table,
            ))
        },
    };
    let refuse_upsert = cx.refuse("bulk_upsert_on");
    let refuse_ignore = cx.refuse("bulk_insert_or_ignore_on");
    let (gen_idents, gen_cols): (Vec<_>, Vec<_>) = fields.uuid_v7_fields.iter().cloned().unzip();
    let shortcuts = quote! {
        async fn bulk_upsert(
            rows: &[Self],
            target: &[&'static str],
            update_cols: &[&'static str],
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
            if rows.is_empty() {
                return ::core::result::Result::Ok(());
            }
            let _query = Self::__rustango_bulk_upsert_query(rows, target, update_cols)?;
            #run_conflict_bulk_insert
        }

        async fn bulk_upsert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
            rows: &[Self],
            target: &[&'static str],
            update_cols: &[&'static str],
            _executor: _E,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
            #refuse_upsert
            if rows.is_empty() {
                return ::core::result::Result::Ok(());
            }
            let _query = Self::__rustango_bulk_upsert_query(rows, target, update_cols)?;
            #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_query, _executor).await.map(drop)
        }

        async fn bulk_insert_or_ignore(
            rows: &[Self],
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
            if rows.is_empty() {
                return ::core::result::Result::Ok(());
            }
            let _query = Self::__rustango_bulk_ignore_query(rows)?;
            #run_conflict_bulk_insert
        }

        async fn bulk_insert_or_ignore_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
            rows: &[Self],
            _executor: _E,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
            #refuse_ignore
            if rows.is_empty() {
                return ::core::result::Result::Ok(());
            }
            let _query = Self::__rustango_bulk_ignore_query(rows)?;
            #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_query, _executor).await.map(drop)
        }
    };
    let inherent = quote! {
        #[doc(hidden)]
        fn __rustango_bulk_upsert_query(
            rows: &[Self],
            target: &[&'static str],
            update_cols: &[&'static str],
        ) -> ::core::result::Result<#root::__rt::core::BulkInsertQuery, #root::__rt::sql::ExecError> {
            let (_columns, _all_rows) = Self::__rustango_bulk_rows(rows)?;
            #[allow(unused_mut)]
            let mut _generated: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
            #(
                if rows.iter().all(|_r| matches!(&_r.#gen_idents, #root::__rt::sql::Auto::Unset)) {
                    _generated.push(#gen_cols);
                }
            )*
            ::core::result::Result::Ok(#root::__rt::core::BulkInsertQuery::new(
                <Self as #root::__rt::core::Model>::SCHEMA,
                _columns,
                _all_rows,
            )
            .on_conflict_do_update(target, update_cols)
            .generated(_generated))
        }

        #[doc(hidden)]
        fn __rustango_bulk_ignore_query(
            rows: &[Self],
        ) -> ::core::result::Result<#root::__rt::core::BulkInsertQuery, #root::__rt::sql::ExecError> {
            let (_columns, _all_rows) = Self::__rustango_bulk_rows(rows)?;
            ::core::result::Result::Ok(#root::__rt::core::BulkInsertQuery::new(
                <Self as #root::__rt::core::Model>::SCHEMA,
                _columns,
                _all_rows,
            )
            .on_conflict_do_nothing())
        }
    };
    (inherent, shortcuts)
}

/// `bulk_update` (`PkShortcuts`).
pub(crate) fn emit_bulk_update(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    // Ergonomic `Model::bulk_update(objs, fields)`.
    // The SQL/IR/executor stack
    // (`BulkUpdateQuery` + `bulk_update_pool` + the per-dialect
    // `write_bulk_update_*` writers) already existed; what was missing
    // was the per-model constructor that maps `&[Self]` + a runtime
    // column list into rows of `[pk, col_vals…]` so callers don't
    // hand-build the IR. Emitted only when the model has a primary key
    // (the PK is the join key and can't itself be updated).
    let bulk_update_rows_run = if audited_fields.is_some() {
        quote!(#root::__rt::audit::bulk_update_with_audit::<Self>(pool, &_query, |_r: &Self| {
            _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Update)
        })
        .await)
    } else {
        quote!(#root::__rt::sql::bulk_update_pool(&_query, pool).await)
    };
    match &fields.primary_key {
        None => quote! {},
        Some(_) => {
            quote! {
                async fn bulk_update(
                    objs: &[Self],
                    fields: &[&str],
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    if objs.is_empty() || fields.is_empty() {
                        return ::core::result::Result::Ok(0);
                    }
                    let _schema = <Self as #root::__rt::core::Model>::SCHEMA;
                    let mut _update_columns: ::std::vec::Vec<&'static str> =
                        ::std::vec::Vec::with_capacity(fields.len());
                    for &_f in fields {
                        let _name = ::std::string::ToString::to_string(_f);
                        let _field = _schema.field_by_name_or_column(_f).ok_or_else(|| {
                            #root::__rt::core::QueryError::__unknown_field(_schema.name, _name.clone())
                        })?;
                        if _field.primary_key {
                            return ::core::result::Result::Err(::core::convert::Into::into(
                                #root::__rt::core::QueryError::__bulk_update_primary_key(
                                    _schema.name,
                                    _name,
                                ),
                            ));
                        }
                        if !_update_columns.contains(&_field.column) {
                            _update_columns.push(_field.column);
                        }
                    }
                    // PK first: the writers expect `[pk, …update cols]`.
                    let _rows: ::std::vec::Vec<::std::vec::Vec<#root::__rt::core::SqlValue>> = objs
                        .iter()
                        .map(|_o| {
                            ::core::iter::once(#root::__rt::sql::HasPkValue::__rustango_pk_value_impl(_o))
                                .chain(_update_columns.iter().filter_map(|_c| {
                                    #root::__rt::sql::HasPkValue::__rustango_column_value(_o, _c)
                                }))
                                .collect()
                        })
                        .collect();
                    let _query = #root::__rt::core::BulkUpdateQuery::new(
                        _schema,
                        _update_columns,
                        _rows,
                    );
                    #bulk_update_rows_run
                }
            }
        }
    }
}
