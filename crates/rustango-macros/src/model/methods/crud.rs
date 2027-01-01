//! The `PkShortcuts` bodies keyed on this model's primary key:
//! `fresh`, `replicate`, `increment`, `increment_each`, `find_or_insert`.

use crate::model::methods::delete::BulkRuns;
use crate::model::methods::ModelCtx;
use crate::util::parse::ident_name;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn emit_pk_reads(cx: &ModelCtx, pk_ident: &syn::Ident, runs: &BulkRuns) -> TokenStream2 {
    let ModelCtx { fields, .. } = *cx;
    let root = &cx.root;
    let BulkRuns {
        bulk_update_run, ..
    } = runs;
    let pk_name = ident_name(pk_ident);
    let other_field_clones = fields
        .column_entries
        .iter()
        .filter(|c| &c.ident != pk_ident)
        .map(|c| {
            let ident = &c.ident;
            quote!(#ident: ::core::clone::Clone::clone(&self.#ident))
        });
    // An `Auto` PK is reset so the copy inserts as a new row.
    let pk_clone_token = if fields.pk_is_auto {
        quote!(#pk_ident: #root::__rt::sql::Auto::Unset)
    } else {
        quote!(#pk_ident: ::core::clone::Clone::clone(&self.#pk_ident))
    };
    quote! {
        async fn fresh(
            &self,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::core::option::Option<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _pk_val: #root::__rt::core::SqlValue = ::core::convert::Into::into(
                ::core::clone::Clone::clone(&self.#pk_ident),
            );
            // By key alone, as `save()` and `delete()` write it.
            let _rows: ::std::vec::Vec<Self> =
                #root::__rt::query::QuerySet::<Self>::default()
                    .without_global_scopes()
                    .filter(#pk_name, _pk_val)
                    .limit(1)
                    .fetch(pool)
                    .await?;
            ::core::result::Result::Ok(_rows.into_iter().next())
        }

        fn replicate(&self) -> Self {
            Self {
                #pk_clone_token,
                #( #other_field_clones, )*
            }
        }

        async fn increment(
            &self,
            col: &str,
            by: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            let _pk_val: #root::__rt::core::SqlValue = ::core::convert::Into::into(
                ::core::clone::Clone::clone(&self.#pk_ident),
            );
            #root::__rt::sql::model_shortcuts::increment_one_pool::<Self>(
                #pk_name,
                _pk_val,
                col,
                by,
                pool,
            )
            .await
        }

        async fn increment_each(
            col: &str,
            by: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            let _query =
                #root::__rt::sql::model_shortcuts::increment_all_query::<Self>(col, by)?;
            #bulk_update_run
        }

        async fn find_or_insert<F>(
            pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
            fallback: F,
        ) -> ::core::result::Result<(Self, bool), #root::__rt::sql::ExecError>
        where
            F: ::core::ops::FnOnce() -> Self,
        {
            let (_row, _created) = #root::__rt::sql::get_or_create_as(
                "find_or_insert",
                #root::__rt::query::QuerySet::<Self>::default().where_key(pk),
                move |_pool: #root::__rt::sql::Pool| async move {
                    let mut _new = fallback();
                    // A row that names its own key is new too: `save` would UPDATE.
                    Self::insert(&mut _new, &_pool).await?;
                    ::core::result::Result::Ok(_new)
                },
                pool,
            )
            .await?;
            ::core::result::Result::Ok((_row, !_created))
        }
    }
}
