//! Aggregate shortcuts: `count`, `sum`, `avg`, `min`, `max`, `value`, `first`, `last`.

use crate::model::methods::ModelCtx;
use crate::util::parse::ident_name;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

/// The aggregate shortcuts; each is empty when a field takes its name.
#[allow(clippy::struct_field_names)] // named as the emitted slots
pub(crate) struct Aggregates {
    pub(crate) count_method: TokenStream2,
    pub(crate) value_method: TokenStream2,
    pub(crate) sum_method: TokenStream2,
    pub(crate) avg_method: TokenStream2,
    pub(crate) min_method: TokenStream2,
    pub(crate) max_method: TokenStream2,
    pub(crate) first_method: TokenStream2,
    pub(crate) last_method: TokenStream2,
}

pub(crate) fn emit_aggregates(cx: &ModelCtx) -> Aggregates {
    let ModelCtx { fields, .. } = *cx;
    let root = &cx.root;
    // 2026-06-07 — field-name / shortcut collision guard.
    //
    // The macro emits both `pub const <field>: <field>_col = ...`
    // (per-field typed-column const, used by the typed-builder
    // surface as `Post::id.eq(...)`) AND `pub async fn <shortcut>(...)`
    // for the Eloquent shortcuts (`count`, `sum`, `min` …). When a
    // model has a field named e.g. `count`, both items would land
    // in the same inherent impl with the same name, and the
    // compiler rejects the derive with "duplicate definitions".
    //
    // Drop the conflicting shortcut for that model. Callers can
    // still reach the same behavior via
    // `QuerySet::<Model>::default().count(&pool)`.
    let column_names: ::std::collections::HashSet<String> = fields
        .column_entries
        .iter()
        .map(|c| ident_name(&c.ident))
        .collect();
    let emit_if_no_field_collision = |name: &str, tokens: TokenStream2| -> TokenStream2 {
        if column_names.contains(name) {
            quote! {}
        } else {
            tokens
        }
    };
    let count_method = emit_if_no_field_collision(
        "count",
        quote! {
            /// Count rows of this model — `SELECT COUNT(*) FROM
            /// <table>`. Eloquent `Model::count()` parity.
            ///
            /// Skipped on models that already declare a field named
            /// `count`. Drop into `QuerySet::<Self>::default().count(&pool)`
            /// in that case.
            ///
            /// # Errors
            /// As [`CounterPool::count`].
            ///
            /// [`CounterPool::count`]: rustango::sql::CounterPool::count
            pub async fn count(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<i64, #root::__rt::sql::ExecError> {
                use #root::__rt::sql::CounterPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .count(pool)
                    .await
            }
        },
    );
    let value_method = emit_if_no_field_collision(
        "value",
        quote! {
            /// Pluck a single scalar from the first row.
            /// Eloquent `Model::query()->value($col)` parity.
            ///
            /// Skipped on models that already declare a field named
            /// `value`. Drop into
            /// `QuerySet::<Self>::default().values_list_flat(col).first::<U>(&pool)` instead.
            ///
            /// # Errors
            /// As `ValuesFlatQuerySet::first`.
            pub async fn value<U>(
                col: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<U>,
                #root::__rt::sql::ExecError,
            >
            where
                U: #root::__rt::sql::FlatScalar,
            {
                let _col_static: &'static str = Self::__resolve_col(col)?;
                #root::__rt::query::QuerySet::<Self>::default()
                    .values_list_flat(_col_static)
                    .first::<U>(pool)
                    .await
            }
        },
    );
    let sum_method = emit_if_no_field_collision(
        "sum",
        quote! {
            /// `SUM(col)` over every row. Eloquent `Model::sum($col)`.
            /// Skipped on models that already declare a field named
            /// `sum`.
            ///
            /// # Errors
            /// As [`#root::sql::fetch_aggregate_pool`].
            pub async fn sum<U>(
                col: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<U>,
                #root::__rt::sql::ExecError,
            >
            where
                ::core::option::Option<U>: #root::__rt::sql::FlatScalar,
            {
                #root::__rt::query::QuerySet::<Self>::default()
                    .sum::<U>(col, pool)
                    .await
            }
        },
    );
    let avg_method = emit_if_no_field_collision(
        "avg",
        quote! {
            /// `AVG(col)`. Eloquent `Model::avg($col)`. Skipped on
            /// models that already declare a field named `avg`.
            ///
            /// # Errors
            /// As [`#root::sql::fetch_aggregate_pool`].
            pub async fn avg<U>(
                col: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<U>,
                #root::__rt::sql::ExecError,
            >
            where
                ::core::option::Option<U>: #root::__rt::sql::FlatScalar,
            {
                #root::__rt::query::QuerySet::<Self>::default()
                    .avg::<U>(col, pool)
                    .await
            }
        },
    );
    let min_method = emit_if_no_field_collision(
        "min",
        quote! {
            /// `MIN(col)`. Eloquent `Model::min($col)`. Skipped on
            /// models that already declare a field named `min`.
            ///
            /// # Errors
            /// As [`#root::sql::fetch_aggregate_pool`].
            pub async fn min<U>(
                col: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<U>,
                #root::__rt::sql::ExecError,
            >
            where
                ::core::option::Option<U>: #root::__rt::sql::FlatScalar,
            {
                #root::__rt::query::QuerySet::<Self>::default()
                    .min::<U>(col, pool)
                    .await
            }
        },
    );
    let max_method = emit_if_no_field_collision(
        "max",
        quote! {
            /// `MAX(col)`. Eloquent `Model::max($col)`. Skipped on
            /// models that already declare a field named `max`.
            ///
            /// # Errors
            /// As [`#root::sql::fetch_aggregate_pool`].
            pub async fn max<U>(
                col: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<U>,
                #root::__rt::sql::ExecError,
            >
            where
                ::core::option::Option<U>: #root::__rt::sql::FlatScalar,
            {
                #root::__rt::query::QuerySet::<Self>::default()
                    .max::<U>(col, pool)
                    .await
            }
        },
    );
    let first_method = emit_if_no_field_collision(
        "first",
        quote! {
            /// First row of this model. Eloquent `Model::first()`.
            /// Skipped on models that already declare a field named
            /// `first`. Drop into `QuerySet::<Self>::default().first(&pool)`.
            ///
            /// # Errors
            /// As `QuerySet::first`.
            pub async fn first(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<Self>,
                #root::__rt::sql::ExecError,
            > {
                #root::__rt::query::QuerySet::<Self>::default()
                    .first(pool)
                    .await
            }
        },
    );
    let last_method = emit_if_no_field_collision(
        "last",
        quote! {
            /// Last row of this model by primary-key DESC.
            /// Eloquent `Model::query()->latest('id')->first()`
            /// parity — fetches the highest-PK row without
            /// requiring the caller to spell the PK column.
            /// Returns `None` on an empty table.
            ///
            /// Equivalent to `QuerySet::<Self>::default().last(&pool)`.
            /// Skipped on models that already declare a field
            /// named `last`.
            ///
            /// # Errors
            /// As `QuerySet::last`.
            pub async fn last(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<Self>,
                #root::__rt::sql::ExecError,
            > {
                #root::__rt::query::QuerySet::<Self>::default()
                    .last(pool)
                    .await
            }
        },
    );
    Aggregates {
        count_method,
        value_method,
        sum_method,
        avg_method,
        min_method,
        max_method,
        first_method,
        last_method,
    }
}
