//! `insert` / `insert_on`, the `&Pool` insert and `insert_or_ignore`.

use crate::model::methods::{restore_auto_now_unless, ModelCtx};
use crate::util::parse::ident_name;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

/// `insert_or_ignore`, as `__InsertOrIgnore`: an audited model has none.
pub(crate) fn emit_insert_or_ignore(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        fields,
        audited_fields,
        ..
    } = *cx;
    let root = &cx.root;
    if audited_fields.is_some() {
        return quote!();
    }
    let body = if fields.has_auto {
        let pushes = &fields.insert_pushes;
        // A row not inserted was never saved, so a Rust-filled value must not stay (#1937).
        let filled = &fields.rust_filled_idents;
        let was_unset: Vec<syn::Ident> = filled
            .iter()
            .map(|i| quote::format_ident!("__{}_was_unset", ident_name(i)))
            .collect();
        quote! {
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
            let _result = #root::__rt::sql::insert_or_ignore(&_query, pool).await;
            if !matches!(_result, ::core::result::Result::Ok(true)) {
                #( if #was_unset { self.#filled = #root::__rt::sql::Auto::Unset; } )*
            }
            _result
        }
    } else {
        let insert_columns = &fields.insert_columns;
        let insert_values = &fields.insert_values;
        quote! {
            let _query = #root::__rt::core::InsertQuery::new(
                <Self as #root::__rt::core::Model>::SCHEMA,
                ::std::vec![ #( #insert_columns ),* ],
                ::std::vec![ #( #insert_values ),* ],
            );
            #root::__rt::sql::insert_or_ignore(&_query, pool).await
        }
    };
    quote! {
        async fn __rustango_insert_or_ignore(
            &mut self,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
            #body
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
        if primary_key.is_some() {
            // Rust-filled Auto PKs (`default_uuid_v7`) leave the list empty (#1934).
            let returning_cols: Vec<proc_macro2::TokenStream> = if fields.returning_cols.is_empty()
            {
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
            } else {
                fields.returning_cols.clone()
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
        quote!()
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
            ::core::result::Result::Err(#root::__rt::sql::ExecError::__missing_primary_key(<Self as #root::__rt::core::Model>::SCHEMA.table))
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
                    return #root::__rt::sql::__macro_internals::insert_owned_on(_query, _executor).await;
                }
                let _row = #root::__rt::sql::__macro_internals::insert_returning_on(_query, _executor)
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
                #root::__rt::sql::__macro_internals::insert_owned_on(self.__rustango_insert_query(), _executor)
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
