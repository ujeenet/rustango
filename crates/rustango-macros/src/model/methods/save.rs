//! `save` / `save_on`, partial saves and the `&Pool` save.

use crate::model::fields::ColumnEntry;
use crate::model::methods::{require_pk_tokens, restore_auto_now_unless, ModelCtx};
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

// `save_pool(&Pool)` — emitted for every model with a PK. The
// audited `save_pool` is built below on the diff path; both share
// `save_partial_methods`, which differ only in how they run `_query`.
pub(crate) fn save_partial_methods(
    cx: &ModelCtx,
    pk_ident: &syn::Ident,
    pk_column_lit: &str,
    run: &TokenStream2,
) -> TokenStream2 {
    let ModelCtx { fields, .. } = *cx;
    let root = &cx.root;
    let save_ret = &cx.save_ret;
    let save_keep = &cx.save_keep;
    let assignments = &fields.update_assignments;
    // Pushed in step with `update_assignments`: one column each.
    let assignment_cols = &fields.upsert_update_columns;
    let require_pk = require_pk_tokens(root, pk_ident, fields.pk_is_auto);
    let write = restore_auto_now_unless(
        &fields.auto_now_idents,
        save_ret,
        save_keep,
        &quote! {
            #require_pk
            // Build only the wanted assignments, so an unnamed
            // `auto_now` field is not stamped.
            let mut _filtered: ::std::vec::Vec<#root::__rt::core::Assignment> =
                ::std::vec::Vec::with_capacity(_wanted_cols.len());
            #(
                if _wanted_cols.contains(#assignment_cols) {
                    _filtered.push(#assignments);
                }
            )*
            if _filtered.is_empty() {
                // All field names valid, but they all map to
                // non-assignable slots (PK column, computed/
                // virtual fields, relations without an
                // assignment). Same no-op as an empty list.
                #root::__rt::tracing::warn!(
                    target: "rustango::save_partial",
                    model = _schema.name,
                    "save_partial: every named field maps to a non-assignable column — no-op"
                );
                return ::core::result::Result::Ok(0);
            }
            let _query = #root::__rt::core::UpdateQuery::new(
                _schema,
                _filtered,
                #root::__rt::core::WhereExpr::Predicate(#root::__rt::core::Filter::new(
                    #pk_column_lit,
                    #root::__rt::core::Op::Eq,
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#pk_ident)
                    ),
                )),
            );
            let _saved = { #run };
            _saved.and_then(#root::__rt::sql::__macro_internals::row_saved)
        },
    );
    quote! {
        /// Save (UPDATE) only the listed Rust-side fields,
        /// leaving every other column untouched. Issue #66.
        ///
        /// `fields` are Rust-side struct field names; the macro
        /// resolves each to its SQL column. Unknown field
        /// names return [`#root::core::QueryError::UnknownField`]
        /// wrapped in `ExecError::Query`. An empty list is a
        /// no-op (returns `Ok(())` and logs a `tracing::warn!`).
        /// On an audited model the audit diff covers only these fields.
        ///
        /// Use this when:
        /// * you only mutated a couple of fields on a wide row
        ///   (avoid re-writing every column on every save), or
        /// * two writers diverged after their initial read and
        ///   you want to preserve the other writer's changes to
        ///   columns you didn't touch.
        ///
        /// Auto-PK models with an unset PK, and a PK with no row,
        /// return `RowNotFound` as [`Self::save`] does — `save_partial` is an
        /// UPDATE-only path. Call [`Self::insert`]
        /// (or [`Self::save`] which dispatches based on
        /// PK state) for the INSERT case.
        ///
        /// # Errors
        /// As [`Self::save`], plus `UnknownField` for
        /// unknown field names.
        pub async fn save_partial(
            &mut self,
            fields: &[&str],
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            if fields.is_empty() {
                #root::__rt::tracing::warn!(
                    target: "rustango::save_partial",
                    model = <Self as #root::__rt::core::Model>::SCHEMA.name,
                    "save_partial called with empty field list — no-op"
                );
                return ::core::result::Result::Ok(0);
            }
            let _schema = <Self as #root::__rt::core::Model>::SCHEMA;
            // Validate field names against the schema.
            let mut _wanted_cols: ::std::collections::HashSet<&'static str> =
                ::std::collections::HashSet::with_capacity(fields.len());
            for f in fields {
                match _schema.field(f) {
                    ::core::option::Option::Some(fs) => {
                        _wanted_cols.insert(fs.column);
                    }
                    ::core::option::Option::None => {
                        return ::core::result::Result::Err(
                            #root::__rt::sql::ExecError::Query(
                                #root::__rt::core::QueryError::UnknownField {
                                    model: _schema.name,
                                    field: (*f).to_owned(),
                                }
                            )
                        );
                    }
                }
            }
            #write
        }

        /// Typed-column counterpart of [`Self::save_partial`] —
        /// issue #67. `fields` is a tuple of [`Column`]
        /// constants whose `Model` matches `Self`; typos and
        /// model mismatches surface at *compile time*
        /// (`Author::name` inside a `Post::save_partial_typed`
        /// call is a type error, no runtime check).
        ///
        /// ```ignore
        /// post.save_partial_typed((Post::title, Post::slug), &pool).await?;
        /// ```
        ///
        /// Lowers to [`Self::save_partial`] under the hood — the
        /// tuple is reduced to a `&[&str]` slice of Rust-side
        /// field names and forwarded.
        ///
        /// [`Column`]: #root::core::Column
        ///
        /// # Errors
        /// As [`Self::save_partial`].
        pub async fn save_partial_typed<
            L: #root::__rt::core::TypedFieldList<Self>,
        >(
            &mut self,
            fields: L,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            let _names = fields.rust_field_names();
            let _refs: ::std::vec::Vec<&str> =
                _names.iter().copied().collect();
            self.save_partial(&_refs, pool).await
        }
    }
}

pub(crate) fn pool_save_plain(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    let expected_value = &cx.expected_value;
    if let Some((pk_ident, pk_col)) = primary_key {
        let pk_column_lit = pk_col.as_str();
        if audited_fields.is_some() {
            quote!()
        } else {
            let partial = save_partial_methods(
                cx,
                pk_ident,
                pk_column_lit,
                &quote!(#root::__rt::sql::update_pool(&_query, pool).await),
            );
            quote! {
                /// Save this row to its table against either backend.
                /// `INSERT` when the `Auto<T>` PK is `Unset`, else
                /// `UPDATE` keyed on the PK; global scopes do not apply.
                /// A PK with no row is `RowNotFound`: use `insert` for a new row.
                ///
                /// # Errors
                /// As [`Self::save`].
                pub async fn save(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    self.__rustango_save_exec(pool).await
                }

                /// [`Self::save`], but only while `column` still holds
                /// `expected` — the value read with the row, such as
                /// `Post::updated_at`. `SaveIf::Stale` when another write
                /// changed it first, or the row is gone: nothing is written,
                /// and the caller reloads. A `NULL` `expected` matches `IS NULL`.
                ///
                /// # Errors
                /// `RowNotFound` for an `Unset` PK; otherwise as [`Self::save`].
                pub async fn save_if<C: #root::__rt::core::Column<Model = Self>>(
                    &mut self,
                    column: C,
                    expected: impl ::core::convert::Into<C::Value>,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<#root::__rt::sql::SaveIf, #root::__rt::sql::ExecError> {
                    self.__rustango_save_if_exec(pool, column, #expected_value)
                        .await
                        .map(#root::__rt::sql::__macro_internals::save_if_outcome)
                }

                #partial
            }
        }
    } else {
        quote!()
    }
}

pub(crate) fn emit_pool_save(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    let expected_value = &cx.expected_value;
    let save_ret = &cx.save_ret;
    let save_keep = &cx.save_keep;
    // Update audited save_pool: now that insert_pool is wired for
    // audited Auto-PK models, save_pool can dispatch Auto::Unset →
    // insert_pool. Non-audited save_pool already does this.
    // v0.23.0-batch25 — diff-style audit on the audited save_pool path.
    // Replaces the snapshot-only emission with a per-backend transaction
    // body that:
    //  1. SELECTs the tracked columns by PK (typed Row::try_get per
    //     column), capturing BEFORE values
    //  2. compiles the UPDATE via pool.dialect() and runs it on the tx
    //  3. builds AFTER pairs from &self
    //  4. diffs BEFORE/AFTER, emits one PendingEntry with
    //     AuditOp::Update + diff_changes(...) on the same tx connection
    //  5. commits
    //
    // Per-backend arms inline the SQL string + placeholder shape, then
    // share the `audit_before_pair_tokens` decoder block (Row::try_get
    // is polymorphic over Row type — the same tokens work against
    // PgRow and MySqlRow as long as the field's Rust type implements
    // both Decode<Postgres> and Decode<MySql>, which Auto<T> +
    // primitives + chrono/uuid/serde_json::Value all do).
    if let Some(tracked) = audited_fields {
        if let Some((pk_ident, pk_col)) = primary_key {
            let pk_column_lit = pk_col.as_str();
            let partial = save_partial_methods(
                cx,
                pk_ident,
                pk_column_lit,
                &quote! {
                    self.__rustango_save_with_diff(
                        pool,
                        &_query,
                        ::core::option::Option::Some(&_wanted_cols),
                    )
                    .await
                },
            );
            // Per-tracked-column BEFORE-pair token list. Each entry
            // is `(col_lit, try_get_returning<value_ty>(row, col_lit) → Json)`.
            // The Row alias resolves to PgRow / MySqlRow per call site,
            // so the same template generates both the PG and MySQL bodies.
            let mk_before_pairs =
                |getter: &dyn Fn(&ColumnEntry) -> TokenStream2| -> Vec<TokenStream2> {
                    tracked
                        .iter()
                        .map(|c| {
                            let getter = getter(c);
                            let column_lit = c.column.as_str();
                            let value_ty = &c.value_ty;
                            quote! {
                                (
                                    #column_lit,
                                    match #getter::<#value_ty>(
                                        _audit_before_row, #column_lit,
                                    ) {
                                        ::core::result::Result::Ok(v) => {
                                            #root::__rt::core::__json_value(&v)
                                        }
                                        ::core::result::Result::Err(_) => #root::__rt::serde_json::Value::Null,
                                    },
                                )
                            }
                        })
                        .collect()
                };
            let before_pairs_pg = mk_before_pairs(&|_| quote!(#root::__rt::sql::try_get_returning));
            let before_pairs_my = mk_before_pairs(&|c| {
                if c.uuid_column {
                    quote!(#root::__rt::sql::try_get_flat_my)
                } else {
                    quote!(#root::__rt::sql::try_get_returning_my)
                }
            });
            let before_pairs_sqlite =
                mk_before_pairs(&|_| quote!(#root::__rt::sql::try_get_returning_sqlite));
            let tracked_cols: Vec<&str> = tracked.iter().map(|c| c.column.as_str()).collect();
            let pk_value_for_bind = if fields.pk_is_auto {
                quote!(self.#pk_ident.require()?)
            } else {
                quote!(::core::clone::Clone::clone(&self.#pk_ident))
            };
            let assignments = &fields.update_assignments;
            let unset_dispatch = if fields.pk_is_auto {
                quote! {
                    if matches!(self.#pk_ident, #root::__rt::sql::Auto::Unset) {
                        return self.insert(pool).await.map(|()| 1u64);
                    }
                }
            } else {
                quote!()
            };
            let write = restore_auto_now_unless(
                &fields.auto_now_idents,
                save_ret,
                save_keep,
                &quote! {
                    let _query = #root::__rt::core::UpdateQuery::new(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        ::std::vec![ #( #assignments ),* ],
                        #root::__rt::core::WhereExpr::Predicate(#root::__rt::core::Filter::new(
                            #pk_column_lit,
                            #root::__rt::core::Op::Eq,
                            ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                                ::core::clone::Clone::clone(&self.#pk_ident)
                            ),
                        )),
                    );
                    self.__rustango_save_with_diff(pool, &_query, ::core::option::Option::None)
                        .await
                        .and_then(#root::__rt::sql::__macro_internals::row_saved)
                },
            );
            let write_if_audited = restore_auto_now_unless(
                &fields.auto_now_idents,
                save_ret,
                save_keep,
                &quote! {
                    let _query = self.__rustango_save_if_query(column, #expected_value)?;
                    self.__rustango_save_with_diff(pool, &_query, ::core::option::Option::None)
                        .await
                },
            );
            quote! {
                /// Save this row on any backend, with a diff audit row
                /// (before and after) in the same transaction. An `Unset`
                /// `Auto` PK inserts instead; a PK with no row is `RowNotFound`.
                ///
                /// The audit row's `changes` JSON contains one
                /// `{ "field": { "before": …, "after": … } }` entry
                /// per tracked column whose value actually changed
                /// Keyed on the PK; global scopes do not apply.
                ///
                /// # Errors
                /// As [`Self::save`].
                pub async fn save(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    #unset_dispatch
                    #write
                }

                /// [`Self::save`], but only while `column` still holds
                /// `expected` — the value read with the row, such as
                /// `Post::updated_at`. `SaveIf::Stale` when another write
                /// changed it first, or the row is gone: nothing is written or
                /// audited, and the caller reloads. A `NULL` `expected` matches `IS NULL`.
                ///
                /// # Errors
                /// `RowNotFound` for an `Unset` PK; otherwise as [`Self::save`].
                pub async fn save_if<C: #root::__rt::core::Column<Model = Self>>(
                    &mut self,
                    column: C,
                    expected: impl ::core::convert::Into<C::Value>,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<#root::__rt::sql::SaveIf, #root::__rt::sql::ExecError> {
                    let _rows: ::core::result::Result<u64, #root::__rt::sql::ExecError> = async {
                        #write_if_audited
                    }
                    .await;
                    _rows.map(#root::__rt::sql::__macro_internals::save_if_outcome)
                }

                /// Run `query` and write its diff entry, limited to `only` columns.
                #[doc(hidden)]
                async fn __rustango_save_with_diff(
                    &self,
                    pool: &#root::__rt::sql::Pool,
                    query: &#root::__rt::core::UpdateQuery,
                    only: ::core::option::Option<&::std::collections::HashSet<&'static str>>,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    let mut _after_pairs = self.__rustango_audit_pairs();
                    if let ::core::option::Option::Some(only) = only {
                        _after_pairs.retain(|(col, _)| only.contains(col));
                    }
                    let _before_query = #root::__rt::audit::before_image_query(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        #pk_column_lit,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            #pk_value_for_bind,
                        ),
                        &[ #( #tracked_cols ),* ],
                    );
                    #root::__rt::audit::save_one_with_diff(
                        pool,
                        query,
                        &_before_query,
                        <Self as #root::__rt::core::Model>::SCHEMA.table,
                        self.__rustango_audit_pk(),
                        _after_pairs,
                        |_audit_before_row| ::std::vec![ #( #before_pairs_pg ),* ],
                        |_audit_before_row| ::std::vec![ #( #before_pairs_my ),* ],
                        |_audit_before_row| ::std::vec![ #( #before_pairs_sqlite ),* ],
                    ).await
                }

                #partial
            }
        } else {
            quote!()
        }
    } else {
        pool_save_plain(cx)
    }
}

pub(crate) fn emit_save(cx: &ModelCtx) -> Option<TokenStream2> {
    let ModelCtx {
        fields,
        primary_key,
        audited_fields,
        upsert_unique,
        ..
    } = *cx;
    let root = &cx.root;
    let save_ret = &cx.save_ret;
    let save_keep = &cx.save_keep;
    let refuse_save = cx.refuse("save_on");
    if let Some((pk_ident, pk_column)) = primary_key {
        let pk_column_lit = pk_column.as_str();
        let assignments = &fields.update_assignments;
        let dispatch_unset = if fields.pk_is_auto {
            quote! {
                if matches!(self.#pk_ident, #root::__rt::sql::Auto::Unset) {
                    return self.__rustango_insert_exec(_executor).await.map(|()| 1u64);
                }
            }
        } else {
            quote!()
        };
        let write = restore_auto_now_unless(
            &fields.auto_now_idents,
            save_ret,
            save_keep,
            &quote! {
                let _query = #root::__rt::core::UpdateQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    ::std::vec![ #( #assignments ),* ],
                    #root::__rt::core::WhereExpr::Predicate(#root::__rt::core::Filter::new(
                        #pk_column_lit,
                        #root::__rt::core::Op::Eq,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&self.#pk_ident)
                        ),
                    )),
                );
                #root::__rt::sql::__macro_internals::update_on(&_query, _executor)
                    .await
                    .and_then(#root::__rt::sql::__macro_internals::row_saved)
            },
        );
        let save_if = emit_save_if(cx, pk_ident, pk_column_lit);
        let upsert = if fields.pk_is_auto {
            let upsert_cols = &fields.upsert_update_columns;
            let upsert_pushes = &fields.insert_pushes;
            let (gen_idents, gen_cols): (Vec<_>, Vec<_>) =
                fields.uuid_v7_fields.iter().cloned().unzip();
            // A `unique_together` hit keeps the stored row's id, so a
            // Rust-filled PK is read back (the one `Auto` not in `returning_cols`).
            let pk_readback = upsert_unique.is_some() && gen_cols.contains(pk_column);
            let mut upsert_returning = fields.returning_cols.clone();
            if pk_readback {
                upsert_returning.push(quote!(#pk_column));
            }
            // A conflict keeps the stored `auto_now_add`, so read it back too.
            // Only a DoUpdate conflict returns a row; DoNothing must stay Ok.
            if !fields.upsert_update_columns.is_empty() {
                upsert_returning.extend(fields.stamp_fields.iter().map(|(_, c)| quote!(#c)));
            }
            let readback_guard = if pk_readback {
                quote! {
                    #root::__rt::sql::__macro_internals::refuse_unreadable_pk(<Self as #root::__rt::core::Model>::SCHEMA, &_executor)?;
                }
            } else {
                quote!()
            };
            let readback_assign = if pk_readback {
                quote! {
                    self.#pk_ident = #root::__rt::sql::Auto::Set(
                        #root::__rt::sql::__macro_internals::returned_uuid(
                            <Self as #root::__rt::core::Model>::SCHEMA, &_row,
                        )?,
                    );
                }
            } else {
                quote!()
            };
            let auto_now_idents = &fields.auto_now_idents;
            // Prefer the first `unique_together`: a server-assigned PK never
            // collides, so a PK-only target would always insert.
            let upsert_target_columns: Vec<String> =
                upsert_unique.map_or_else(|| vec![pk_column.clone()], <[String]>::to_vec);
            let upsert_target_lits = upsert_target_columns
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            let conflict_clause = if fields.upsert_update_columns.is_empty() {
                quote!(#root::__rt::core::ConflictClause::DoNothing)
            } else {
                quote!(#root::__rt::core::ConflictClause::DoUpdate {
                    target: ::std::vec![ #( #upsert_target_lits ),* ],
                    update_columns: ::std::vec![ #( #upsert_cols ),* ],
                })
            };
            let unit_ret = quote!(::core::result::Result<(), #root::__rt::sql::ExecError>);
            let unit_keep = quote!(_saved.is_ok());
            let exec_body = restore_auto_now_unless(
                auto_now_idents,
                &unit_ret,
                &unit_keep,
                &quote! {
                    let _query = self.__rustango_upsert_query();
                    // Every `Auto` filled Rust-side: nothing to read back.
                    if _query.returning.is_empty() {
                        return #root::__rt::sql::__macro_internals::insert_owned_on(_query, _executor)
                            .await;
                    }
                    #readback_guard
                    let _row = #root::__rt::sql::__macro_internals::insert_returning_on(_query, _executor)
                    .await?;
                    #readback_assign
                    #root::__rt::sql::apply_auto_pk(_row, self)
                },
            );
            let pool_body = if audited_fields.is_some() {
                restore_auto_now_unless(
                    auto_now_idents,
                    &unit_ret,
                    &unit_keep,
                    &quote! {
                        let _query = self.__rustango_upsert_query();
                        #root::__rt::audit::insert_one_with_audit(pool, &_query, self, |_m: &Self, _op| {
                            _m.__rustango_audit_entry(_op)
                        })
                        .await
                    },
                )
            } else {
                quote!(self.__rustango_upsert_exec(pool).await)
            };
            let refuse_upsert = cx.refuse("upsert_on");
            quote! {
                /// Insert this row, or update the row it conflicts with: one
                /// `INSERT … ON CONFLICT` (MySQL: `ON DUPLICATE KEY UPDATE`).
                /// The target is the first `unique_together`, else the PK.
                /// Fills the `Auto<T>` fields from the written row. MySQL has no
                /// `RETURNING`, so a model with `auto_now_add` columns pays one
                /// extra `SELECT` by PK, on the same connection, to read them.
                ///
                /// # Errors
                /// As [`Self::insert`].
                pub async fn upsert(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #pool_body
                }

                /// [`Self::upsert`] on any [`#root::sql::SqlExecutor`]. An
                /// audited model refuses it: use [`Self::upsert`].
                ///
                /// # Errors
                /// As [`Self::upsert`].
                pub async fn upsert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                    &mut self,
                    _executor: _E,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #refuse_upsert
                    self.__rustango_upsert_exec(_executor).await
                }

                #[doc(hidden)]
                pub async fn __rustango_upsert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                    &mut self,
                    _executor: _E,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #exec_body
                }

                /// The upsert statement; stamps `auto_now` like `save`.
                #[doc(hidden)]
                pub fn __rustango_upsert_query(&mut self) -> #root::__rt::core::InsertQuery {
                    let mut _columns: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
                    let mut _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                        ::std::vec::Vec::new();
                    #[allow(unused_mut)]
                    let mut _generated: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
                    #(
                        if matches!(&self.#gen_idents, #root::__rt::sql::Auto::Unset) {
                            _generated.push(#gen_cols);
                        }
                    )*
                    #( self.#auto_now_idents = #root::__rt::sql::Auto::Set(#root::__rt::sql::__macro_internals::now_micros()); )*
                    #( #upsert_pushes )*
                    #root::__rt::core::InsertQuery::new(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        _columns,
                        _values,
                    )
                    .returning(::std::vec![ #( #upsert_returning ),* ])
                    .on_conflict(#conflict_clause)
                    .generated(_generated)
                }
            }
        } else {
            quote!()
        };
        Some(quote! {
            /// [`Self::save`] on any [`#root::sql::SqlExecutor`]: a held
            /// `PoolConn`, a `PoolTx`, a tenant connection or a Postgres sqlx
            /// executor. An audited model refuses it: use [`Self::save`].
            ///
            /// # Errors
            /// As [`Self::save`].
            pub async fn save_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #refuse_save
                self.__rustango_save_exec(_executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_save_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #dispatch_unset
                #write
            }

            #save_if

            #upsert
        })
    } else {
        None
    }
}

/// `save_if_on` and its exec / query halves: a save guarded on one column's value.
fn emit_save_if(cx: &ModelCtx, pk_ident: &syn::Ident, pk_column_lit: &str) -> TokenStream2 {
    let fields = cx.fields;
    let root = &cx.root;
    let expected_value = &cx.expected_value;
    let save_ret = &cx.save_ret;
    let save_keep = &cx.save_keep;
    let assignments = &fields.update_assignments;
    let write_if = restore_auto_now_unless(
        &fields.auto_now_idents,
        save_ret,
        save_keep,
        &quote! {
            let _query = self.__rustango_save_if_query(_column, _expected)?;
            #root::__rt::sql::__macro_internals::update_on(&_query, _executor).await
        },
    );
    let require_pk = require_pk_tokens(root, pk_ident, fields.pk_is_auto);
    let refuse_save_if = cx.refuse("save_if_on");
    quote! {
        /// [`Self::save_if`] on any [`#root::sql::SqlExecutor`]. An
        /// audited model refuses it: use [`Self::save_if`].
        ///
        /// # Errors
        /// As [`Self::save_if`].
        pub async fn save_if_on<
            '_c,
            _E: #root::__rt::sql::SqlExecutor<'_c>,
            C: #root::__rt::core::Column<Model = Self>,
        >(
            &mut self,
            column: C,
            expected: impl ::core::convert::Into<C::Value>,
            _executor: _E,
        ) -> ::core::result::Result<#root::__rt::sql::SaveIf, #root::__rt::sql::ExecError> {
            #refuse_save_if
            self.__rustango_save_if_exec(_executor, column, #expected_value)
                .await
                .map(#root::__rt::sql::__macro_internals::save_if_outcome)
        }

        #[doc(hidden)]
        pub async fn __rustango_save_if_exec<
            '_c,
            _E: #root::__rt::sql::SqlExecutor<'_c>,
            C: #root::__rt::core::Column<Model = Self>,
        >(
            &mut self,
            _executor: _E,
            _column: C,
            _expected: #root::__rt::core::SqlValue,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            #write_if
        }

        /// The save's `UPDATE`, keyed on the PK and on `C` holding `expected`.
        #[doc(hidden)]
        pub fn __rustango_save_if_query<C: #root::__rt::core::Column<Model = Self>>(
            &mut self,
            _column: C,
            expected: #root::__rt::core::SqlValue,
        ) -> ::core::result::Result<#root::__rt::core::UpdateQuery, #root::__rt::sql::ExecError> {
            #require_pk
            let column = <C as #root::__rt::core::Column>::COLUMN;
            let _guard = if matches!(expected, #root::__rt::core::SqlValue::Null) {
                #root::__rt::core::Filter::new(
                    column,
                    #root::__rt::core::Op::IsNull,
                    #root::__rt::core::SqlValue::Bool(true),
                )
            } else {
                #root::__rt::core::Filter::new(column, #root::__rt::core::Op::SameInstant, expected)
            };
            ::core::result::Result::Ok(#root::__rt::core::UpdateQuery::new(
                <Self as #root::__rt::core::Model>::SCHEMA,
                ::std::vec![ #( #assignments ),* ],
                #root::__rt::core::WhereExpr::and_predicates(::std::vec![
                    #root::__rt::core::Filter::new(
                        #pk_column_lit,
                        #root::__rt::core::Op::Eq,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&self.#pk_ident)
                        ),
                    ),
                    _guard,
                ]),
            ))
        }
    }
}
