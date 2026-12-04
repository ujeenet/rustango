//! Row reads by key: `refresh_from_db`, `fresh`, `replicate`, `find*`.

use crate::model::methods::aggregate::Aggregates;
use crate::model::methods::delete::BulkRuns;
use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn emit_refresh(cx: &ModelCtx, pk_ident: &syn::Ident, runs: &BulkRuns) -> TokenStream2 {
    let root = &cx.root;
    let BulkRuns {
        bulk_update_run, ..
    } = runs;
    quote! {
        /// Re-SELECT this row by its primary key and overwrite
        /// every in-memory field with the freshly-fetched value.
        /// Issue #825.
        ///
        /// Use this when the row may have been modified by another
        /// process / connection / job since you read it — e.g. after
        /// a queued task callback, or to re-sync stale UI state
        /// before re-saving.
        ///
        /// Returns [`ExecError::Driver(sqlx::Error::RowNotFound)`]
        /// when the primary key no longer matches any row (e.g.
        /// the row was deleted concurrently).
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`]; also `RowNotFound` when
        /// the PK no longer exists.
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn refresh_from_db(
            &mut self,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
            match self.fresh(pool).await? {
                ::core::option::Option::Some(_fresh) => {
                    *self = _fresh;
                    ::core::result::Result::Ok(())
                }
                ::core::option::Option::None => ::core::result::Result::Err(
                    #root::__rt::sql::ExecError::Driver(
                        #root::__rt::sql::sqlx::Error::RowNotFound,
                    ),
                ),
            }
        }

        /// Atomically increment the integer column `col` by
        /// `by` for this row. Equivalent to
        /// `UPDATE <table> SET <col> = <col> + $1 WHERE <pk> = $2`.
        ///
        /// **Doesn't mutate `self`** — the in-memory copy is now
        /// stale; call [`Self::refresh_from_db`] /
        /// [`Self::fresh`] to re-sync. Returns the rows-
        /// affected count (0 when the PK doesn't match any row,
        /// 1 on success).
        ///
        /// `col` is the Rust field name as a string; unknown
        /// fields surface as `UnknownField` at runtime. Negative
        /// `by` values atomically decrement (see also
        /// [`Self::decrement`]).
        ///
        /// # Errors
        /// As [`UpdaterPool::execute_pool`].
        ///
        /// [`UpdaterPool::execute_pool`]: rustango::sql::UpdaterPool::execute_pool
        pub async fn increment(
            &self,
            col: &str,
            by: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            Self::__increment_one(self, col, by, pool).await
        }

        /// Sibling of [`Self::increment`] — atomically
        /// decrement this row's `col` by `by`. Eloquent
        /// `$model->decrement($col, $by)` parity. Equivalent to
        /// `self.increment(col, -by, &pool)`; the separate name
        /// keeps call sites readable.
        ///
        /// # Errors
        /// As [`Self::increment`].
        pub async fn decrement(
            &self,
            col: &str,
            by: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            Self::__increment_one(self, col, -by, pool).await
        }

        /// Bulk-increment: add `by` to `col` on every row of the
        /// table. Eloquent `Model::query()->increment($col, $by)`
        /// parity. Use for counters, score adjustments, view
        /// rollups.
        ///
        /// # Errors
        /// As [`UpdaterPool::execute_pool`].
        ///
        /// [`UpdaterPool::execute_pool`]: rustango::sql::UpdaterPool::execute_pool
        pub async fn increment_each(
            col: &str,
            by: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            Self::__increment_all(col, by, pool).await
        }

        /// Sibling of [`Self::increment_each`] — bulk-decrement.
        ///
        /// # Errors
        /// As [`Self::increment_each`].
        pub async fn decrement_each(
            col: &str,
            by: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            Self::__increment_all(col, -by, pool).await
        }

        /// Internal: forward to
        /// [`#root::sql::model_shortcuts::increment_one_pool`].
        /// One-line wrapper kept as a per-Model method so the
        /// macro's emitted `increment` / `decrement` instance
        /// calls don't have to thread `Self` through manually.
        #[doc(hidden)]
        pub async fn __increment_one(
            this: &Self,
            col: &str,
            by: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            let _pk_val: #root::__rt::core::SqlValue = ::core::convert::Into::into(
                ::core::clone::Clone::clone(&this.#pk_ident),
            );
            #root::__rt::sql::model_shortcuts::increment_one_pool::<Self>(
                ::core::stringify!(#pk_ident),
                _pk_val,
                col,
                by,
                pool,
            )
            .await
        }

        /// Internal: run
        /// [`#root::sql::model_shortcuts::increment_all_query`].
        #[doc(hidden)]
        pub async fn __increment_all(
            col: &str,
            by: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            let _query =
                #root::__rt::sql::model_shortcuts::increment_all_query::<Self>(col, by)?;
            #bulk_update_run
        }

        /// Internal: forward to
        /// [`#root::sql::model_shortcuts::resolve_col`].
        #[doc(hidden)]
        pub fn __resolve_col(
            col: &str,
        ) -> ::core::result::Result<&'static str, #root::__rt::sql::ExecError> {
            #root::__rt::sql::model_shortcuts::resolve_col::<Self>(col)
        }

        /// Internal: forward to
        /// [`#root::sql::model_shortcuts::add_signed_expr`].
        #[doc(hidden)]
        #[must_use]
        pub fn __add_signed_expr(
            col_static: &'static str,
            signed_by: i64,
        ) -> #root::__rt::core::Expr {
            #root::__rt::sql::model_shortcuts::add_signed_expr(col_static, signed_by)
        }
    }
}

pub(crate) fn emit_fresh_replicate(
    cx: &ModelCtx,
    pk_ident: &syn::Ident,
    agg: &Aggregates,
) -> TokenStream2 {
    let ModelCtx { fields, .. } = *cx;
    let root = &cx.root;
    let Aggregates {
        first_method,
        last_method,
        ..
    } = agg;
    let other_field_clones: Vec<TokenStream2> = fields
        .column_entries
        .iter()
        .filter(|c| &c.ident != pk_ident)
        .map(|c| {
            let ident = &c.ident;
            quote! {
                #ident: ::core::clone::Clone::clone(&self.#ident)
            }
        })
        .collect();
    let pk_clone_token = if fields.pk_is_auto {
        quote! { #pk_ident: #root::__rt::sql::Auto::Unset }
    } else {
        quote! { #pk_ident: ::core::clone::Clone::clone(&self.#pk_ident) }
    };
    let replicate_doc = if fields.pk_is_auto {
        quote! {
            /// Eloquent-style `replicate()` — return a clone of this
            /// row with the primary key reset to [`Auto::Unset`] so
            /// the copy is ready for `insert_pool` / `save_pool` to
            /// allocate a fresh autoincrement value. Every other
            /// field is `Clone`d verbatim. Issue #825.
            ///
            /// `auto_now_add` / `auto_now` timestamp fields are
            /// **not** reset (Eloquent's `replicate` doesn't reset
            /// them either) — pass them through the normal insert
            /// path if you want fresh values, or assign them
            /// explicitly after the call.
        }
    } else {
        quote! {
            /// Eloquent-style `replicate()` — clone this row
            /// verbatim. Because the primary key is **not** an
            /// `Auto<T>`, the clone keeps the source PK; the
            /// caller must overwrite `copy.<pk>` before inserting
            /// to avoid a unique-key violation. Issue #825.
        }
    };
    quote! {
        /// Re-SELECT this row by its primary key and return a
        /// **new** instance with the freshly-fetched fields.
        /// Eloquent `Model::fresh()` parity — non-mutating
        /// counterpart of [`Self::refresh_from_db`].
        ///
        /// Returns `Ok(None)` when the row was deleted
        /// concurrently — vs [`Self::refresh_from_db`]
        /// which surfaces that as `RowNotFound` because
        /// in-place mutation has nothing to write to.
        ///
        /// Useful when you want to compare the in-memory
        /// instance against the persisted state (audit-style
        /// diffs, conflict detection) without mutating the
        /// reference you already hold.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn fresh(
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
                    .filter(::core::stringify!(#pk_ident), _pk_val)
                    .limit(1)
                    .fetch(pool)
                    .await?;
            ::core::result::Result::Ok(_rows.into_iter().next())
        }

        #replicate_doc
        #[must_use]
        pub fn replicate(&self) -> Self {
            Self {
                #pk_clone_token,
                #( #other_field_clones, )*
            }
        }

        #first_method

        #last_method

        /// Throwing counterpart of [`Self::first`] —
        /// errors with `RowNotFound` when the table is empty.
        /// Eloquent `Model::firstOrFail()` parity.
        ///
        /// # Errors
        /// As [`Self::first`]; additionally
        /// [`sqlx::Error::RowNotFound`] on empty tables.
        ///
        /// [`sqlx::Error::RowNotFound`]: rustango::sql::sqlx::Error::RowNotFound
        pub async fn first_or_fail(
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError> {
            // Route through the queryset rather than `Self::first`,
            // which is suppressed on models with a field named
            // `first` (field/shortcut collision guard).
            match #root::__rt::query::QuerySet::<Self>::default().first(pool).await? {
                ::core::option::Option::Some(_row) => ::core::result::Result::Ok(_row),
                ::core::option::Option::None => ::core::result::Result::Err(
                    #root::__rt::sql::ExecError::Driver(
                        #root::__rt::sql::sqlx::Error::RowNotFound,
                    ),
                ),
            }
        }
    }
}

pub(crate) fn emit_find(cx: &ModelCtx, pk_ident: &syn::Ident) -> TokenStream2 {
    let root = &cx.root;
    quote! {
        /// Fetch every row of this model from `pool`. Eloquent
        /// `Model::all()` parity — a thin wrapper over
        /// `QuerySet::<Self>::default().fetch(pool)`.
        ///
        /// **Use with care on large tables** — there's no
        /// pagination or limit; the entire table is materialized
        /// into memory. For anything beyond fixture / lookup
        /// tables, page through `QuerySet::<Self>::default()
        /// .order_by(...).limit(N).offset(M).fetch(pool)`
        /// or stream via `.iterator(chunk_size)`.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn all(
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<::std::vec::Vec<Self>, #root::__rt::sql::ExecError>
        {
            use #root::__rt::sql::FetcherPool as _;
            #root::__rt::query::QuerySet::<Self>::default()
                .fetch(pool)
                .await
        }

        /// Look up every row whose primary key is in `pks`.
        /// Returns the matching rows in **inventory** order — NOT
        /// the order of `pks`. Empty `pks` returns an empty
        /// `Vec`. Eloquent `Model::find([1, 2, 3])` (when called
        /// with a list) parity.
        ///
        /// Thin wrapper over `QuerySet::<Self>::default()
        /// .filter("<pk>__in", SqlValue::List([...])).fetch(pool)`.
        /// Caller-supplied PKs that don't match a row are
        /// silently skipped (the returned vec is shorter than
        /// the input list). For an order-preserving / "fail
        /// when any missing" variant, build the queryset
        /// explicitly with `in_bulk` instead.
        ///
        /// Accepts any iterable whose elements are
        /// `Into<SqlValue>` — `Vec<i64>`, `&[i64]`, `[i64; N]`,
        /// `Vec<Uuid>`, etc.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn find_many<V>(
            pks: impl ::core::iter::IntoIterator<Item = V>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        >
        where
            V: ::core::convert::Into<#root::__rt::core::SqlValue>,
        {
            use #root::__rt::sql::FetcherPool as _;
            let _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                pks.into_iter().map(::core::convert::Into::into).collect();
            if _values.is_empty() {
                return ::core::result::Result::Ok(::std::vec::Vec::new());
            }
            let _key = ::std::format!("{}__in", ::core::stringify!(#pk_ident));
            let _batches = #root::__rt::sql::__rustango_in_batches::<Self>(pool, _values)?;
            let _split = _batches.len() > 1;
            let mut _rows = ::std::vec::Vec::new();
            for _keys in _batches {
                _rows.extend(
                    #root::__rt::query::QuerySet::<Self>::default()
                        .filter(&_key, #root::__rt::core::SqlValue::List(_keys))
                        .fetch(pool)
                        .await?,
                );
            }
            if _split {
                _rows = #root::__rt::sql::__rustango_dedupe_by_pk(_rows);
            }
            ::core::result::Result::Ok(_rows)
        }

        /// Look up the row whose primary key equals `pk`. Returns
        /// `Ok(None)` when no row matches, rather than erroring.
        /// Eloquent `Model::find`
        /// shape — accepts any value `Into<SqlValue>`.
        ///
        /// One-liner shortcut for the common
        /// `QuerySet::<Self>::default().filter("<pk_field>", pk)
        /// .limit(1).fetch(pool).await?.into_iter().next()`
        /// dance.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn find(
            pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<::core::option::Option<Self>, #root::__rt::sql::ExecError>
        {
            use #root::__rt::sql::FetcherPool as _;
            // `where_key` fits an integer to the key's width.
            let mut _rows: ::std::vec::Vec<Self> =
                #root::__rt::query::QuerySet::<Self>::default()
                    .where_key(pk)
                    .limit(1)
                    .fetch(pool)
                    .await?;
            ::core::result::Result::Ok(_rows.into_iter().next())
        }

        /// Look up the row whose primary key equals `pk`. Errors
        /// when no row matches — the throwing counterpart of
        /// [`Self::find`]. Eloquent `Model::findOrFail`
        /// parity.
        ///
        /// Translates the miss into
        /// [`ExecError::Driver`]\([`sqlx::Error::RowNotFound`])\)
        /// so callers can `?`-bubble straight through the typical
        /// `ExecError` error chain.
        ///
        /// # Errors
        /// As [`Self::find`]; additionally
        /// [`sqlx::Error::RowNotFound`] when no row matches.
        ///
        /// [`ExecError::Driver`]: rustango::sql::ExecError::Driver
        /// [`sqlx::Error::RowNotFound`]: rustango::sql::sqlx::Error::RowNotFound
        pub async fn find_or_fail(
            pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError> {
            match Self::find(pk, pool).await? {
                ::core::option::Option::Some(_row) => ::core::result::Result::Ok(_row),
                ::core::option::Option::None => ::core::result::Result::Err(
                    #root::__rt::sql::ExecError::Driver(
                        #root::__rt::sql::sqlx::Error::RowNotFound,
                    ),
                ),
            }
        }

        /// Look up multiple rows by primary key, **failing** if
        /// any requested PK is missing. Eloquent
        /// `Model::findOrFail([1, 2, 3])` parity. Returns rows in
        /// inventory order (NOT request order — same as
        /// [`Self::find_many`]).
        ///
        /// Empty `pks` returns an empty `Vec` (no rows requested
        /// → nothing to fail on).
        ///
        /// Differs from [`Self::find_many`] in that this method
        /// requires every PK to resolve. If even one is missing,
        /// the call surfaces `sqlx::Error::RowNotFound` (wrapped
        /// in `ExecError::Driver`). A key counts as found when the
        /// database matches it to a row, so repeats and keys its
        /// collation folds together (`abc` / `ABC` on MySQL) pass.
        ///
        /// # Errors
        /// As [`Self::find_many`], plus `RowNotFound` when a
        /// requested PK matches no row.
        pub async fn find_many_or_fail<V>(
            pks: impl ::core::iter::IntoIterator<Item = V>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        >
        where
            V: ::core::convert::Into<#root::__rt::core::SqlValue>,
        {
            let _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                pks.into_iter().map(::core::convert::Into::into).collect();
            if _values.is_empty() {
                return ::core::result::Result::Ok(::std::vec::Vec::new());
            }
            use #root::__rt::sql::ExistsPool as _;
            let mut _seen: ::std::collections::HashSet<
                ::std::string::String,
            > = ::std::collections::HashSet::new();
            let mut _keys: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                ::std::vec::Vec::new();
            for v in &_values {
                if _seen.insert(v.to_display_string()) {
                    _keys.push(::core::clone::Clone::clone(v));
                }
            }
            let _rows = Self::find_many(_values, pool).await?;
            let _found: ::std::collections::HashSet<::std::string::String> = _rows
                .iter()
                .map(|r| r.__rustango_pk_value().to_display_string())
                .collect();
            // A key with no exact twin among the rows may still match one
            // under the column's collation: the database decides.
            for _key in _keys {
                if _found.contains(&_key.to_display_string()) {
                    continue;
                }
                let _hit = #root::__rt::query::QuerySet::<Self>::default()
                    .where_key(_key)
                    .exists(pool)
                    .await?;
                if !_hit {
                    return ::core::result::Result::Err(
                        #root::__rt::sql::ExecError::Driver(
                            #root::__rt::sql::sqlx::Error::RowNotFound,
                        ),
                    );
                }
            }
            ::core::result::Result::Ok(_rows)
        }
    }
}

pub(crate) fn emit_find_or(cx: &ModelCtx) -> TokenStream2 {
    let root = &cx.root;
    quote! {
        /// Find by primary key or run `fallback` to produce a
        /// default row to return. Eloquent
        /// `Model::findOr($pk, fn() => …)` parity.
        ///
        /// Unlike [`Self::find_or_fail`] (which raises on
        /// miss), this is the "give me something sensible"
        /// branch: typical use is "fetch the user's row, else
        /// fall back to an anonymous/guest stub".
        ///
        /// `fallback` runs only when no row matches — the DB
        /// round-trip happens unconditionally.
        ///
        /// # Errors
        /// As [`Self::find`].
        pub async fn find_or<F>(
            pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
            fallback: F,
        ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError>
        where
            F: ::core::ops::FnOnce() -> Self,
        {
            ::core::result::Result::Ok(
                Self::find(pk, pool).await?.unwrap_or_else(fallback),
            )
        }

        /// Same as [`Self::find_or`] but also returns a `bool`
        /// indicating whether the row was found in the DB
        /// (`true`) or freshly built from `fallback` (`false`).
        /// Eloquent `Model::findOrNew($pk, [attrs])` parity —
        /// in PHP the returned model also exposes `->exists`;
        /// here that's surfaced as the second tuple element.
        ///
        /// Useful for edit-or-create form handlers where the
        /// caller needs to know whether to PATCH or POST when
        /// the user submits the form.
        ///
        /// # Errors
        /// As [`Self::find`].
        pub async fn find_or_new<F>(
            pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
            fallback: F,
        ) -> ::core::result::Result<(Self, bool), #root::__rt::sql::ExecError>
        where
            F: ::core::ops::FnOnce() -> Self,
        {
            match Self::find(pk, pool).await? {
                ::core::option::Option::Some(_row) => ::core::result::Result::Ok((_row, true)),
                ::core::option::Option::None => {
                    ::core::result::Result::Ok((fallback(), false))
                }
            }
        }

        /// Eloquent `Model::findOrCreate(pk, defaults)` — like
        /// [`Self::find_or_new`] but **persists** the new row
        /// when the PK isn't found. Returns `(row, exists: bool)`
        /// — `exists=true` when the PK was found,
        /// `false` when a fresh row was inserted.
        ///
        /// ```ignore
        /// let (post, found) = Post::find_or_insert(
        ///     pk,
        ///     &pool,
        ///     || Post { id: Auto::default(), title: "new".into() },
        /// ).await?;
        /// // `found` true → returned existing row;
        /// // `found` false → fallback was inserted, `post.id` populated.
        /// ```
        ///
        /// **Caveat**: two concurrent calls that both miss the
        /// find can both INSERT, violating uniqueness. Wrap in a
        /// transaction or rely on a UNIQUE constraint + handle
        /// the conflict error if you need race-free semantics.
        ///
        /// # Errors
        /// As [`Self::find`] and [`Self::save`].
        pub async fn find_or_insert<F>(
            pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
            fallback: F,
        ) -> ::core::result::Result<(Self, bool), #root::__rt::sql::ExecError>
        where
            F: ::core::ops::FnOnce() -> Self,
        {
            if let ::core::option::Option::Some(_row) = Self::find(pk, pool).await? {
                return ::core::result::Result::Ok((_row, true));
            }
            let mut _new = fallback();
            _new.save(pool).await?;
            ::core::result::Result::Ok((_new, false))
        }

        /// Fetch the first row of the table, or run `fallback`
        /// when the table is empty. Eloquent
        /// `Model::firstOr(fn() => …)` parity.
        ///
        /// # Errors
        /// As [`Self::first`].
        pub async fn first_or<F>(
            pool: &#root::__rt::sql::Pool,
            fallback: F,
        ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError>
        where
            F: ::core::ops::FnOnce() -> Self,
        {
            // Route through the queryset rather than `Self::first`,
            // which is suppressed on models with a field named
            // `first` (field/shortcut collision guard).
            ::core::result::Result::Ok(
                #root::__rt::query::QuerySet::<Self>::default()
                    .first(pool)
                    .await?
                    .unwrap_or_else(fallback),
            )
        }

        /// Fetch exactly one row matching `<col> = <val>`. Errors
        /// when zero rows match (`ExecError::Driver(RowNotFound)`)
        /// or more than one matches
        /// (`ExecError::Query(QueryError::Sql(MultipleRowsReturned))`).
        /// Eloquent `Model::sole($col, $val)` parity.
        ///
        /// # Errors
        /// As [`Self::where_`] plus the explicit
        /// `RowNotFound` / `MultipleRowsReturned` cases above.
        pub async fn sole(
            col: &str,
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError> {
            let mut _rows = Self::where_(col, val, pool).await?;
            match _rows.len() {
                0 => ::core::result::Result::Err(
                    #root::__rt::sql::ExecError::Driver(
                        #root::__rt::sql::sqlx::Error::RowNotFound,
                    ),
                ),
                1 => ::core::result::Result::Ok(_rows.remove(0)),
                n => ::core::result::Result::Err(
                    #root::__rt::sql::ExecError::MultipleRowsReturned {
                        op: "sole",
                        table: <Self as #root::__rt::core::Model>::SCHEMA.name,
                        count: n,
                    },
                ),
            }
        }
    }
}
