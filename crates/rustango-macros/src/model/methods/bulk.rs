//! Bulk insert, upsert and update.

use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn emit_bulk_insert(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    // `bulk_insert(&Pool)`: audited models write their rows and one
    // `Create` entry each in one transaction.
    let bulk_pool_body = if audited_fields.is_some() {
        quote! {
            let mut _tx = #root::__rt::sql::__macro_internals::write_tx(pool).await?;
            Self::__rustango_bulk_insert_exec(rows, &mut *_tx).await?;
            // MySQL has no RETURNING: a database-filled PK stays unset.
            if rows.iter().any(|_row| _row.__rustango_audit_pk().is_empty()) {
                return ::core::result::Result::Err(#root::__rt::sql::ExecError::AuditUnsupported {
                    table: <Self as #root::__rt::core::Model>::SCHEMA.table,
                    reason: "MySQL has no RETURNING to read the written rows",
                });
            }
            let _entries: ::std::vec::Vec<#root::__rt::audit::PendingEntry> = rows
                .iter()
                .map(|_row| _row.__rustango_audit_entry(#root::__rt::audit::AuditOp::Create))
                .collect();
            #root::__rt::audit::__emit_many_tx(&mut _tx, &_entries).await?;
            _tx.commit().await?;
            ::core::result::Result::Ok(())
        }
    } else {
        quote!(Self::__rustango_bulk_insert_exec(rows, pool).await)
    };
    let refuse_bulk = cx.refuse("bulk_insert_on");
    if fields.has_auto {
        let cols_no_auto = &fields.bulk_columns_no_auto;
        let cols_all = &fields.bulk_columns_all;
        let pushes_no_auto = &fields.bulk_pushes_no_auto;
        let pushes_all = &fields.bulk_pushes_all;
        let returning_cols = &fields.returning_cols;
        let uniformity = &fields.bulk_auto_uniformity;
        let fill_in_place = &fields.bulk_fill_in_place;
        // The DB-filled `Auto` picks the path; Rust-filled ones fill per row (#1950).
        let first_auto_ident = fields
            .first_db_auto
            .as_ref()
            .map(|(ident, _)| ident)
            .or(fields.first_auto_ident.as_ref())
            .expect("has_auto implies first_auto_ident is Some");
        quote! {
            /// Bulk-insert `rows`: one statement, or one per chunk in one
            /// transaction past the bind cap. Every row's `Auto<T>` PK must
            /// be `Auto::Unset` (the database fills it) or every one `Set`.
            /// Each row's `Auto` fields are read back from `RETURNING`; MySQL
            /// has none, so it leaves them unset. An empty slice is a no-op.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for validation,
            /// SQL-writing, mixed-Auto rejection, or driver failures.
            pub async fn bulk_insert(
                rows: &mut [Self],
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #bulk_pool_body
            }

            /// [`Self::bulk_insert`] on any [`#root::sql::SqlExecutor`]. An
            /// audited model refuses it: use [`Self::bulk_insert`].
            ///
            /// # Errors
            /// As [`Self::bulk_insert`].
            pub async fn bulk_insert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &mut [Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_bulk
                Self::__rustango_bulk_insert_exec(rows, _executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_bulk_insert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &mut [Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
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
                    #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_executor, _query).await?;
                if _returned.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                if _returned.len() != rows.len() {
                    return ::core::result::Result::Err(#root::__rt::sql::ExecError::Sql(
                        #root::__rt::sql::SqlError::BulkInsertReturningMismatch {
                            expected: rows.len(),
                            actual: _returned.len(),
                        },
                    ));
                }
                for (_row, _row_mut) in _returned.into_iter().zip(rows.iter_mut()) {
                    #root::__rt::sql::apply_auto_pk(_row, _row_mut)?;
                }
                ::core::result::Result::Ok(())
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
            /// Bulk-insert `rows`: one statement, or one per chunk in one
            /// transaction past the bind cap. An empty slice is a no-op.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for validation,
            /// SQL-writing, or driver failures.
            pub async fn bulk_insert(
                rows: &[Self],
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #bulk_pool_body
            }

            /// [`Self::bulk_insert`] on any [`#root::sql::SqlExecutor`]. An
            /// audited model refuses it: use [`Self::bulk_insert`].
            ///
            /// # Errors
            /// As [`Self::bulk_insert`].
            pub async fn bulk_insert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &[Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_bulk
                Self::__rustango_bulk_insert_exec(rows, _executor).await
            }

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
                #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_executor, _query)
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
    }
}

pub(crate) fn emit_bulk_upsert(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    // Tri-dialect `bulk_upsert_pool` — issue #267 / T1.5. Always emitted
    // (no postgres-feature gate); routes through the existing
    // `bulk_insert_pool` + per-dialect conflict writer. Its columns come
    // from `__rustango_bulk_rows`, as `bulk_insert`'s do.
    // Audited models audit each written row; MySQL, with no RETURNING,
    // is refused there (#1747, #1795).
    let run_conflict_bulk_insert = match (audited_fields.is_some(), primary_key.is_some()) {
        (false, _) => quote!(#root::__rt::sql::bulk_insert_pool(pool, &_query).await),
        (true, true) => quote! {
            #root::__rt::audit::bulk_insert_with_audit::<Self>(pool, &_query, |_r: &Self, _op| {
                _r.__rustango_audit_entry(_op)
            })
            .await
        },
        (true, false) => quote! {
            ::core::result::Result::Err(#root::__rt::sql::ExecError::MissingPrimaryKey {
                table: <Self as #root::__rt::core::Model>::SCHEMA.table,
            })
        },
    };
    let refuse_upsert = cx.refuse("bulk_upsert_on");
    let refuse_ignore = cx.refuse("bulk_insert_or_ignore_on");
    {
        let (gen_idents, gen_cols): (Vec<_>, Vec<_>) =
            fields.uuid_v7_fields.iter().cloned().unzip();
        quote! {
            /// Tri-dialect bulk insert that updates on conflict — the
            /// "import a batch idempotently" shape. Issue #267 / T1.5.
            ///
            /// Per-row values are extracted and lowered into a
            /// [`#root::core::BulkInsertQuery`] with
            /// `on_conflict = DoUpdate { target, update_columns }`. The
            /// writer dispatches per-dialect:
            /// * Postgres / SQLite: `INSERT … ON CONFLICT (target) DO UPDATE SET col = EXCLUDED.col`
            /// * MySQL: `INSERT … ON DUPLICATE KEY UPDATE col = VALUES(col)`; refused when
            ///   `target` is not the only unique key, since MySQL matches every UNIQUE index
            ///
            /// `target` names the column(s) whose unique constraint
            /// defines the conflict (typically a `unique` or
            /// `unique_together` natural-key column, NOT the `Auto<T>`
            /// PK). `update_cols` names the columns to overwrite on
            /// conflict — every other column is left untouched on the
            /// existing row.
            ///
            /// A database-filled `Auto` PK follows [`Self::bulk_insert`]: all
            /// `Unset` leaves it to the database, all `Set` writes it (so
            /// `target = ["id"]` updates by id), a mix is `BulkAutoMixed`.
            /// Rows repeating a `target` key: the last one wins.
            /// Empty slice is a no-op. On an audited model each written
            /// row gets a `create` or `update` audit row; MySQL refuses it.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for validation,
            /// SQL-writing, or driver failures.
            pub async fn bulk_upsert_pool(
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

            /// [`Self::bulk_upsert_pool`] on a [`#root::sql::SqlExecutor`]. An
            /// audited model is refused.
            ///
            /// # Errors
            /// As [`Self::bulk_upsert_pool`].
            pub async fn bulk_upsert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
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
                #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_executor, _query).await.map(drop)
            }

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

            /// Tri-dialect `bulk_create(ignore_conflicts=True)` — silently
            /// skip rows that would violate a unique constraint. Issue
            /// #267 / T1.5. Same per-dialect dispatch as
            /// [`Self::bulk_upsert_pool`] but with `ON CONFLICT … DO
            /// NOTHING` (Postgres / SQLite) / `ON DUPLICATE KEY UPDATE
            /// <pivot> = <pivot>` (MySQL no-op write).
            ///
            /// # Errors
            /// As [`Self::bulk_upsert_pool`].
            pub async fn bulk_insert_or_ignore_pool(
                rows: &[Self],
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                let _query = Self::__rustango_bulk_ignore_query(rows)?;
                #run_conflict_bulk_insert
            }

            /// [`Self::bulk_insert_or_ignore_pool`] on a
            /// [`#root::sql::SqlExecutor`]. An audited model is refused.
            ///
            /// # Errors
            /// As [`Self::bulk_insert_or_ignore_pool`].
            pub async fn bulk_insert_or_ignore_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &[Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_ignore
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                let _query = Self::__rustango_bulk_ignore_query(rows)?;
                #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_executor, _query).await.map(drop)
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
        }
    }
}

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
        quote!(#root::__rt::sql::bulk_update_pool(pool, &_query).await)
    };
    match &fields.primary_key {
        None => quote! {},
        Some((pk_ident, pk_col)) => {
            // One pair of match arms per non-PK column: a validation arm
            // resolving the runtime name to its `&'static str` column,
            // and a value arm pushing that field off the row.
            let mut col_arms: Vec<TokenStream2> = Vec::new();
            let mut val_arms: Vec<TokenStream2> = Vec::new();
            for entry in &fields.column_entries {
                if &entry.column == pk_col {
                    continue;
                }
                let col = &entry.column;
                let ident = &entry.ident;
                col_arms.push(quote! { #col => #col, });
                val_arms.push(quote! {
                    #col => _row_vals.push(
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&_o.#ident)
                        )
                    ),
                });
            }
            quote! {
                /// Write per-row-different values for the named `fields`
                /// across every object in `objs`, matched by primary key.
                /// Past the backend's bind cap the rows go in batches inside
                /// one transaction, so the update is all or none.
                ///
                /// `fields` names the **columns** to update. The primary
                /// key identifies each row and cannot itself be updated
                /// (pass it and you get
                /// [`#root::core::QueryError::BulkUpdatePrimaryKey`]).
                /// Empty `objs` or `fields` is a no-op returning `0`.
                /// Objects whose PK matches no row are simply not updated.
                /// Returns the number of rows affected.
                ///
                /// Tri-dialect: lowers to a
                /// [`#root::core::BulkUpdateQuery`] and dispatches
                /// per-backend — `UPDATE … FROM (VALUES …)` on Postgres,
                /// a CTE + correlated subquery on SQLite, an inner
                /// `JOIN (VALUES …)` on MySQL.
                ///
                /// # Errors
                /// [`#root::core::QueryError::UnknownField`] for a name
                /// that isn't a column on this model,
                /// [`#root::core::QueryError::BulkUpdatePrimaryKey`] if
                /// `fields` names the PK, or [`#root::sql::ExecError`] for
                /// SQL-writing / driver failures.
                pub async fn bulk_update(
                    objs: &[Self],
                    fields: &[&str],
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    if objs.is_empty() || fields.is_empty() {
                        return ::core::result::Result::Ok(0);
                    }
                    let _model_name = <Self as #root::__rt::core::Model>::SCHEMA.name;
                    let mut _update_columns: ::std::vec::Vec<&'static str> =
                        ::std::vec::Vec::with_capacity(fields.len());
                    for &_f in fields {
                        let _col: &'static str = match _f {
                            #pk_col => {
                                return ::core::result::Result::Err(
                                    ::core::convert::Into::into(
                                        #root::__rt::core::QueryError::BulkUpdatePrimaryKey {
                                            model: _model_name,
                                            field: ::std::string::ToString::to_string(_f),
                                        }
                                    )
                                );
                            }
                            #( #col_arms )*
                            _ => {
                                return ::core::result::Result::Err(
                                    ::core::convert::Into::into(
                                        #root::__rt::core::QueryError::UnknownField {
                                            model: _model_name,
                                            field: ::std::string::ToString::to_string(_f),
                                        }
                                    )
                                );
                            }
                        };
                        // A model whose only field is the primary key emits no
                        // non-PK arms, so every arm above diverges and this push
                        // is genuinely unreachable — correct, since such a model
                        // has nothing to bulk-update. Scoped to the statement
                        // rather than the fn so a real unreachability elsewhere
                        // in this body still warns. Without it every PK-only
                        // model warns in the *user's* crate, which they cannot
                        // act on (#1290).
                        #[allow(unreachable_code)]
                        _update_columns.push(_col);
                    }
                    let mut _rows: ::std::vec::Vec<
                        ::std::vec::Vec<#root::__rt::core::SqlValue>,
                    > = ::std::vec::Vec::with_capacity(objs.len());
                    for _o in objs.iter() {
                        let mut _row_vals: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                            ::std::vec::Vec::with_capacity(fields.len() + 1);
                        // PK first — the writers expect `[pk, …update cols]`.
                        _row_vals.push(
                            ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                                ::core::clone::Clone::clone(&_o.#pk_ident)
                            )
                        );
                        for &_f in fields {
                            match _f {
                                #( #val_arms )*
                                // Unreachable: every name was validated
                                // against the same arm set above.
                                _ => {}
                            }
                        }
                        _rows.push(_row_vals);
                    }
                    let _query = #root::__rt::core::BulkUpdateQuery::new(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        _update_columns,
                        _rows,
                    );
                    #bulk_update_rows_run
                }
            }
        }
    }
}
