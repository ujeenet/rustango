//! `insert` / `insert_on` and the `&Pool` insert.

use crate::model::methods::{restore_auto_now_unless, ModelCtx};
use crate::util::parse::ident_name;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn pool_insert_plain(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    // `insert_pool(&Pool)` — v0.23.0-batch9. Non-audited models only
    // (audit-on-connection over &Pool needs a bi-dialect transaction
    // helper, deferred). Two body shapes:
    // - has_auto: build InsertQuery skipping Auto::Unset columns,
    //   request Auto cols in `returning`, dispatch via
    //   `insert_returning_pool`, then on the returned `PgRow` /
    //   `MySqlAutoId(id)` enum — pull each Auto field from the PG
    //   row OR drop the single i64 into the first Auto field on MySQL
    //   (multi-Auto models on MySQL error at runtime since
    //   `LAST_INSERT_ID()` only reports one)
    // - non-Auto: build InsertQuery with explicit columns/values and
    //   call `insert_pool` (no returning needed)
    // pool_insert_method body for the audited Auto-PK case is moved
    // to after audit_pair_tokens / audit_pk_to_string (they live
    // ~150 lines below). This block keeps the non-audited and
    // non-Auto branches in place — the audited Auto-PK arm is
    // computed below and merged via the dispatch helper variable.
    if audited_fields.is_some() && !fields.has_auto {
        // Audited models with explicit (non-Auto) PKs go through
        // the non-Auto insert path below — the audit emit is one
        // round-trip after the INSERT inside the same tx via
        // audit::save_one_with_audit? No, INSERT semantics
        // differ. For non-Auto PK + audited, route through a
        // dedicated insert + audit emit on the same tx, but defer
        // the macro emission to the audit-bundle-aware block below
        // — this `quote!()` placeholder gets overwritten there.
        quote!()
    } else if audited_fields.is_some() && fields.has_auto {
        // Audited Auto-PK insert_pool — assembled after the audit
        // bundles. Placeholder; real emission below.
        quote!()
    } else if fields.has_auto {
        let pushes = &fields.insert_pushes;
        // A row not inserted was never saved, so a Rust-filled value must not stay (#1937).
        let filled = &fields.rust_filled_idents;
        let was_unset: Vec<syn::Ident> = filled
            .iter()
            .map(|i| quote::format_ident!("__{}_was_unset", ident_name(i)))
            .collect();
        let insert_or_ignore_call = quote! {
            #( let #was_unset = matches!(&self.#filled, #root::__rt::sql::Auto::Unset); )*
            let mut _columns: ::std::vec::Vec<&'static str> =
                ::std::vec::Vec::new();
            let mut _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                ::std::vec::Vec::new();
            #( #pushes )*
            let _query = #root::__rt::core::InsertQuery::new(
                <Self as #root::__rt::core::Model>::SCHEMA,
                _columns,
                _values,
            );
            let _result = #root::__rt::sql::insert_or_ignore(pool, &_query).await;
            if !matches!(_result, ::core::result::Result::Ok(true)) {
                #( if #was_unset { self.#filled = #root::__rt::sql::Auto::Unset; } )*
            }
            _result
        };
        // When every `Auto<T>` field is filled Rust-side
        // (`default_uuid_v7`, issue #823), there is no column to read
        // back from the database — `returning_cols` is empty. Route
        // through plain `insert_pool` instead of
        // `insert_returning_pool` to skip the redundant RETURNING /
        // LAST_INSERT_ID round-trip.
        if fields.returning_cols.is_empty() {
            quote! {

                /// Eloquent `Model::insertOrIgnore()` — same shape
                /// as the auto-PK branch above. Returns `Ok(true)`
                /// when inserted, `Ok(false)` when a conflict caused
                /// the INSERT to silently skip.
                ///
                /// # Errors
                /// As [`Self::insert`].
                pub async fn insert_or_ignore(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
                    #insert_or_ignore_call
                }
            }
        } else {
            quote! {

                /// Eloquent `Model::insertOrIgnore()` — INSERT this
                /// row or silently skip on unique-constraint
                /// violation. Returns `Ok(true)` when a row was
                /// inserted, `Ok(false)` when a conflict caused the
                /// INSERT to silently skip.
                ///
                /// **Caveat on auto-PK models**: when the row is
                /// skipped (conflict), this instance's `Auto<T>`
                /// fields stay `Unset` — no PK is back-populated
                /// because the server didn't auto-assign one. For
                /// "insert then read back the PK or the existing
                /// row's PK", use the `upsert` family or
                /// `get_or_create`.
                ///
                /// # Errors
                /// As [`Self::insert`].
                pub async fn insert_or_ignore(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
                    #insert_or_ignore_call
                }
            }
        }
    } else {
        let insert_columns = &fields.insert_columns;
        let insert_values = &fields.insert_values;
        quote! {

            /// Eloquent `Model::insertOrIgnore()` — INSERT this row
            /// or silently skip on unique-constraint violation. Maps
            /// to per-dialect "INSERT ... DO NOTHING on conflict":
            /// PG `INSERT … ON CONFLICT DO NOTHING`, SQLite
            /// `INSERT … ON CONFLICT DO NOTHING` (3.24+), MySQL an
            /// `ON DUPLICATE KEY UPDATE` that leaves the row as is.
            ///
            /// Returns `Ok(true)` when a row was inserted,
            /// `Ok(false)` when a conflict caused the INSERT to
            /// silently skip.
            ///
            /// Use for "create-if-absent" patterns where you don't
            /// need the row back. For "find-or-create with the row
            /// returned", use the queryset-level
            /// `crate::sql::get_or_create` free function.
            ///
            /// # Errors
            /// As [`Self::insert`], plus any dialect-specific
            /// translation error from the ConflictClause writer.
            pub async fn insert_or_ignore(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
                let _query = #root::__rt::core::InsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    ::std::vec![ #( #insert_columns ),* ],
                    ::std::vec![ #( #insert_values ),* ],
                );
                #root::__rt::sql::insert_or_ignore(pool, &_query).await
            }
        }
    }
}

pub(crate) fn emit_pool_insert(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    // Audited `insert_pool` (overrides the placeholder set higher up
    // in the function). v0.23.0-batch22 — both Auto-PK and non-Auto-PK
    // audited models get insert_pool routing through
    // audit::insert_one_with_audit (per-backend tx wraps INSERT
    // + auto-PK readback + audit emit). Snapshot-style audit (the
    // PendingEntry's `changes` carries post-write field values).
    if audited_fields.is_some() {
        if let Some(_) = primary_key {
            // Rust-filled Auto PKs (`default_uuid_v7`) leave the list empty (#1934).
            let returning_cols: Vec<proc_macro2::TokenStream> = if !fields.returning_cols.is_empty()
            {
                fields.returning_cols.clone()
            } else {
                // Non-Auto-PK: still need RETURNING something for the
                // audit helper's contract (it errors on empty
                // returning). Return the PK column so the audit row
                // can carry the assigned PK back. Some non-Auto PKs
                // are server-side-default (e.g. UUIDv4 default), so
                // RETURNING is genuinely useful.
                primary_key
                    .map(|(_, col)| {
                        let lit = col.as_str();
                        vec![quote!(#lit)]
                    })
                    .unwrap_or_default()
            };
            // A failed COMMIT rolls the row back: put the read-back values back too.
            let assigned: Vec<syn::Ident> = fields
                .auto_field_idents
                .iter()
                .map(|(ident, _, _)| ident.clone())
                .collect();
            let body = restore_auto_now_unless(
                &assigned,
                &quote!(::core::result::Result<(), #root::__rt::sql::ExecError>),
                &quote!(_saved.is_ok()),
                &quote! {
                    let mut _query = self.__rustango_insert_query();
                    // The audit row needs the PK even when Rust filled it.
                    if _query.returning.is_empty() {
                        _query.returning = ::std::vec![ #( #returning_cols ),* ];
                    }
                    #root::__rt::audit::insert_one_with_audit(pool, &_query, self, |_m: &Self, _op| {
                        _m.__rustango_audit_entry(_op)
                    })
                    .await
                },
            );
            quote! {
                /// Insert this row on any backend, with its audit row in the
                /// same transaction.
                ///
                /// Snapshot-style audit (post-write field values).
                ///
                /// # Errors
                /// As [`Self::insert`].
                pub async fn insert(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #body
                }
            }
        } else {
            quote!()
        }
    } else {
        // Keep the non-audited pool_insert_method we built earlier.
        pool_insert_plain(cx)
    }
}

pub(crate) fn emit_insert(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        primary_key,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    let refuse_insert = cx.refuse("insert_on");
    // The audited `insert` is built with the PK methods; an audited model
    // without a PK has no row to name, so its insert refuses.
    let audited_insert = audited_fields.is_some() && primary_key.is_some();
    let insert_pool_body = if audited_fields.is_some() {
        quote! {
            ::core::result::Result::Err(#root::__rt::sql::ExecError::MissingPrimaryKey {
                table: <Self as #root::__rt::core::Model>::SCHEMA.table,
            })
        }
    } else {
        quote!(self.__rustango_insert_exec(pool).await)
    };
    let plain_insert_auto = if audited_insert {
        quote!()
    } else {
        quote! {
            /// Insert this row on any backend, reading each `Auto` field
            /// back from the written row.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for SQL-writing or driver failures.
            pub async fn insert(
                &mut self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #insert_pool_body
            }
        }
    };
    let plain_insert_plain = if audited_insert {
        quote!()
    } else {
        quote! {
            /// Insert this row on any backend.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for SQL-writing or driver failures.
            pub async fn insert(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #insert_pool_body
            }
        }
    };
    if fields.has_auto {
        let pushes = &fields.insert_pushes;
        let returning_cols = &fields.returning_cols;
        quote! {
            #plain_insert_auto
            /// [`Self::insert`] on any [`#root::sql::SqlExecutor`]. An audited
            /// model refuses it: use [`Self::insert`].
            ///
            /// # Errors
            /// As [`Self::insert`].
            pub async fn insert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_insert
                self.__rustango_insert_exec(_executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_insert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                let _query = self.__rustango_insert_query();
                // Every `Auto` filled Rust-side: nothing to read back.
                if _query.returning.is_empty() {
                    return #root::__rt::sql::__macro_internals::insert_owned_on(_executor, _query).await;
                }
                let _row = #root::__rt::sql::__macro_internals::insert_returning_on(
                    _executor, _query,
                )
                .await?;
                #root::__rt::sql::apply_auto_pk(_row, self)
            }

            /// The INSERT for this row; fills Rust-side `Auto` values first.
            #[doc(hidden)]
            pub fn __rustango_insert_query(&mut self) -> #root::__rt::core::InsertQuery {
                let mut _columns: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
                let mut _values: ::std::vec::Vec<#root::__rt::core::SqlValue> = ::std::vec::Vec::new();
                #( #pushes )*
                #root::__rt::core::InsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    _columns,
                    _values,
                )
                .returning(::std::vec![ #( #returning_cols ),* ])
            }

        }
    } else {
        let insert_columns = &fields.insert_columns;
        let insert_values = &fields.insert_values;
        quote! {
            #plain_insert_plain
            /// [`Self::insert`] on any [`#root::sql::SqlExecutor`]. An audited
            /// model refuses it: use [`Self::insert`].
            ///
            /// # Errors
            /// As [`Self::insert`].
            pub async fn insert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &self,
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_insert
                self.__rustango_insert_exec(_executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_insert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &self,
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #root::__rt::sql::__macro_internals::insert_owned_on(
                    _executor,
                    self.__rustango_insert_query(),
                )
                .await
            }

            /// The INSERT for this row.
            #[doc(hidden)]
            pub fn __rustango_insert_query(&self) -> #root::__rt::core::InsertQuery {
                #root::__rt::core::InsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    ::std::vec![ #( #insert_columns ),* ],
                    ::std::vec![ #( #insert_values ),* ],
                )
            }

        }
    }
}
