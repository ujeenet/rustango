//! Primary-key accessors and the auto-PK readback impl.

use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn emit_pk_value_helper(cx: &ModelCtx) -> Option<TokenStream2> {
    let ModelCtx { primary_key, .. } = *cx;
    let root = &cx.root;
    primary_key.map(|(pk_ident, _)| {
        quote! {
            /// Hidden runtime accessor for the primary-key value as a
            /// [`SqlValue`]. Used by reverse-relation helpers
            /// (`<parent>::<child>_set`) emitted from sibling models'
            /// FK fields. Not part of the public API.
            #[doc(hidden)]
            pub fn __rustango_pk_value(&self) -> #root::__rt::core::SqlValue {
                ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                    ::core::clone::Clone::clone(&self.#pk_ident)
                )
            }
        }
    })
}

pub(crate) fn emit_has_pk_value_impl(cx: &ModelCtx) -> Option<TokenStream2> {
    let ModelCtx {
        struct_name,
        fields,
        primary_key,
        ..
    } = *cx;
    let root = &cx.root;
    primary_key.map(|(pk_ident, _)| {
        let column_arms = fields.column_entries.iter().map(|entry| {
            let col = &entry.column;
            let ident = &entry.ident;
            quote! {
                #col => ::core::option::Option::Some(
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#ident)
                    )
                ),
            }
        });
        quote! {
            impl #root::__rt::sql::HasPkValue for #struct_name {
                fn __rustango_pk_value_impl(&self) -> #root::__rt::core::SqlValue {
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#pk_ident)
                    )
                }
                fn __rustango_column_value(
                    &self,
                    column: &str,
                ) -> ::core::option::Option<#root::__rt::core::SqlValue> {
                    match column {
                        #( #column_arms )*
                        _ => ::core::option::Option::None,
                    }
                }
            }
        }
    })
}

pub(crate) fn emit_assign_auto_pk_pool_impl(cx: &ModelCtx) -> TokenStream2 {
    let ModelCtx {
        struct_name,
        fields,
        ..
    } = *cx;
    let root = &cx.root;
    // `AssignAutoPkPool` impl lets `apply_auto_pk`
    // dispatch to the right per-backend body without the macro emitting
    // any `#[cfg(feature = …)]` arm into consumer code. Always emitted
    // so audited models with non-Auto PKs (which still go through
    // `insert_one_with_audit` → `apply_auto_pk`) link.
    {
        let auto_assigns = &fields.auto_assigns;
        // SQLite ≥ 3.35 supports the same RETURNING shape as Postgres,
        // so the body is structurally identical to `auto_assigns` —
        // only the helper name swaps from `try_get_returning` to
        // `try_get_returning_sqlite` so the closure typechecks against
        // a `SqliteRow` instead of a `PgRow`.
        let auto_assigns_sqlite: Vec<TokenStream2> = fields
            .auto_field_idents
            .iter()
            .map(|(ident, column, uuid)| {
                // A UUID a column default wrote is TEXT, not the 16 bytes sqlx binds.
                if *uuid {
                    return quote! {
                        self.#ident = #root::__rt::sql::Auto::Set(#root::__rt::sql::try_get_flat_sqlite(
                            _returning_row, #column
                        )?);
                    };
                }
                quote! {
                    self.#ident = #root::__rt::sql::try_get_returning_sqlite(
                        _returning_row, #column
                    )?;
                }
            })
            .collect();
        // Decode each `generated_as` column from the same
        // RETURNING row (PG/SQLite). Plain-typed fields, so the field's
        // own type drives the decode (no `Auto<T>` wrapper).
        let generated_assigns: Vec<TokenStream2> = fields
            .generated_field_idents
            .iter()
            .map(|(ident, column)| {
                quote! {
                    self.#ident = #root::__rt::sql::try_get_returning(_returning_row, #column)?;
                }
            })
            .collect();
        let generated_assigns_sqlite: Vec<TokenStream2> = fields
            .generated_field_idents
            .iter()
            .map(|(ident, column)| {
                quote! {
                    self.#ident = #root::__rt::sql::try_get_returning_sqlite(
                        _returning_row, #column
                    )?;
                }
            })
            .collect();
        // An upsert's `auto_now_add` read-back: only when the row carries it.
        let stamp_assigns: Vec<TokenStream2> = fields
            .stamp_fields
            .iter()
            .map(|(ident, column)| {
                quote! {
                    if #root::__rt::sql::returning_has_pg(_returning_row, #column) {
                        self.#ident = #root::__rt::sql::try_get_returning(_returning_row, #column)?;
                    }
                }
            })
            .collect();
        let stamp_assigns_sqlite: Vec<TokenStream2> = fields
            .stamp_fields
            .iter()
            .map(|(ident, column)| {
                quote! {
                    if #root::__rt::sql::returning_has_sqlite(_returning_row, #column) {
                        self.#ident = #root::__rt::sql::try_get_returning_sqlite(
                            _returning_row, #column
                        )?;
                    }
                }
            })
            .collect();
        // An upsert may have kept a row with another Rust-made key.
        let made_pk = cx.primary_key.and_then(|(_, pk)| {
            fields
                .uuid_v7_fields
                .iter()
                .find(|(_, column)| column == pk)
        });
        let made_pk_assign = made_pk.map(|(ident, column)| {
            quote! {
                if #root::__rt::sql::returning_has_pg(_returning_row, #column) {
                    self.#ident = #root::__rt::sql::try_get_returning(_returning_row, #column)?;
                }
            }
        });
        let made_pk_assign_sqlite = made_pk.map(|(ident, column)| {
            quote! {
                if #root::__rt::sql::returning_has_sqlite(_returning_row, #column) {
                    self.#ident = #root::__rt::sql::Auto::Set(#root::__rt::sql::try_get_flat_sqlite(
                        _returning_row, #column
                    )?);
                }
            }
        });
        let stamp_assigns_my: Vec<TokenStream2> = fields
            .stamp_fields
            .iter()
            .map(|(ident, column)| {
                quote! {
                    self.#ident = #root::__rt::sql::try_get_returning_my(_returning_row, #column)?;
                }
            })
            .collect();
        let mysql_body = if let Some((first, value_ty)) = fields.first_db_auto.as_ref() {
            // The MySQL `LAST_INSERT_ID()` is always i64. Route through
            // `MysqlAutoIdSet` so Auto<i32> narrows safely and
            // Auto<Uuid>/etc. fail to link against MySQL (intended —
            // those models can't use AUTO_INCREMENT). The trait is only
            // touched on the MySQL arm at runtime, so PG-only consumers
            // never see the bound failure.
            //
            // Models with multiple `Auto<T>` fields (e.g.
            // Auto<i64> PK + auto_now_add timestamp) would fail at
            // runtime with "multi-column RETURNING". MySQL has no
            // multi-column RETURNING semantic and a follow-up SELECT
            // would need cross-trait plumbing. Pragmatic shape: succeed
            // with the FIRST Auto field populated from LAST_INSERT_ID();
            // any other Auto fields stay `Auto::Unset`. Callers that
            // need the DB-defaulted timestamp / UUID can re-fetch the
            // row by PK after `save_pool`. Fixes the cookbook chapter
            // 12 dialect divergence.
            quote! {
                let _converted = <#value_ty as #root::__rt::sql::MysqlAutoIdSet>
                    ::rustango_from_mysql_auto_id(_id)?;
                self.#first = #root::__rt::sql::Auto::Set(_converted);
                ::core::result::Result::Ok(())
            }
        } else {
            quote! {
                let _ = _id;
                ::core::result::Result::Ok(())
            }
        };
        quote! {
            impl #root::__rt::sql::AssignAutoPkPool for #struct_name {
                fn __rustango_assign_from_pg_row(
                    &mut self,
                    _returning_row: &#root::__rt::sql::PgReturningRow,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #made_pk_assign
                    #( #auto_assigns )*
                    #( #generated_assigns )*
                    #( #stamp_assigns )*
                    ::core::result::Result::Ok(())
                }
                fn __rustango_assign_from_mysql_id(
                    &mut self,
                    _id: i64,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #mysql_body
                }
                fn __rustango_assign_from_mysql_row(
                    &mut self,
                    _returning_row: &#root::__rt::sql::MyReturningRow,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #( #stamp_assigns_my )*
                    ::core::result::Result::Ok(())
                }
                fn __rustango_assign_from_sqlite_row(
                    &mut self,
                    _returning_row: &#root::__rt::sql::SqliteReturningRow,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #made_pk_assign_sqlite
                    #( #auto_assigns_sqlite )*
                    #( #generated_assigns_sqlite )*
                    #( #stamp_assigns_sqlite )*
                    ::core::result::Result::Ok(())
                }
            }
        }
    }
}
