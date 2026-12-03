//! `QuerySet` shortcuts: `where_*`, paging, `pluck`, chunking, manager accessors.

use crate::model::methods::aggregate::Aggregates;
use crate::model::methods::delete::BulkRuns;
use crate::model::methods::ModelCtx;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

pub(crate) fn emit_pluck_chunk(cx: &ModelCtx) -> TokenStream2 {
    let root = &cx.root;
    quote! {
        /// Single-column projection — `SELECT <col> FROM
        /// <table>`. Returns `Vec<U>` where each element is the
        /// decoded value of the column. Eloquent
        /// `Model::pluck($column)` parity.
        ///
        /// Thin wrapper over `QuerySet::<Self>::default()
        /// .values_list_flat(col).fetch::<U>(pool)`. `U` is a
        /// `FlatScalar`; use `Option<_>` for a nullable column.
        ///
        /// # Errors
        /// As `ValuesFlatQuerySet::fetch`.
        pub async fn pluck<U>(
            col: &'static str,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<::std::vec::Vec<U>, #root::__rt::sql::ExecError>
        where
            U: #root::__rt::sql::FlatScalar,
        {
            #root::__rt::query::QuerySet::<Self>::default()
                .values_list_flat(col)
                .fetch::<U>(pool)
                .await
        }

        /// Eloquent `Model::chunk($n, fn ($chunk) { ... })` —
        /// stream every row of this model in batches of `n`,
        /// invoking the callback once per batch. Stable PK-ASC
        /// ordering so the LIMIT/OFFSET pagination is
        /// deterministic across drivers.
        ///
        /// The callback is async — it can do further DB work
        /// (writes, related-row lookups, queue dispatch) per
        /// batch. Return `Err(...)` from the callback to abort
        /// the iteration early; the error bubbles up.
        ///
        /// **When to use**: bulk processing flows that can't
        /// fit the whole table in memory — sending newsletters,
        /// running data migrations, computing summary
        /// statistics. For small / known-bounded tables, plain
        /// `Self::all(&pool)` is simpler.
        ///
        /// **Caveat**: ascending OFFSET pagination is O(N²) on
        /// large tables. For multi-million-row scans prefer
        /// keyset-by-PK (the standard "WHERE id > last_seen"
        /// shape) over `chunk(...)`.
        ///
        /// Skipped on models without a primary key — chunking
        /// needs a stable order to avoid skipping / repeating
        /// rows across batches.
        pub async fn chunk<F, Fut>(
            n: i64,
            pool: &#root::__rt::sql::Pool,
            mut cb: F,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError>
        where
            F: ::core::ops::FnMut(::std::vec::Vec<Self>) -> Fut,
            Fut: ::core::future::Future<
                Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
            >,
        {
            use #root::__rt::sql::FetcherPool as _;
            // The field name: `filter` / `order_by` take fields, not columns.
            let pk_col = match <Self as #root::__rt::core::Model>::SCHEMA.primary_key() {
                ::core::option::Option::Some(f) => f.name,
                ::core::option::Option::None => {
                    return ::core::result::Result::Ok(());
                }
            };
            let mut offset: i64 = 0;
            loop {
                let rows: ::std::vec::Vec<Self> =
                    #root::__rt::query::QuerySet::<Self>::default()
                        .order_by(&[(pk_col, false)])
                        .limit(n)
                        .offset(offset)
                        .fetch(pool)
                        .await?;
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                let len = rows.len() as i64;
                cb(rows).await?;
                if len < n {
                    return ::core::result::Result::Ok(());
                }
                offset += n;
            }
        }

        /// Eloquent `Model::chunkById($n, fn (...))` — same
        /// per-batch callback shape as [`Self::chunk`], but uses
        /// **keyset pagination** (`WHERE pk > last_seen LIMIT n`)
        /// instead of OFFSET. O(N) total scan vs OFFSET's O(N²)
        /// — the right choice for multi-million-row sweeps.
        ///
        /// The keyset compares the primary key in its own type,
        /// so any orderable PK works (`i32`, `i64`, UUID, string).
        ///
        /// Callback errors abort iteration; the error bubbles up
        /// unchanged. Empty table → callback invoked zero times.
        pub async fn chunk_by_id<F, Fut>(
            n: i64,
            pool: &#root::__rt::sql::Pool,
            mut cb: F,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError>
        where
            F: ::core::ops::FnMut(::std::vec::Vec<Self>) -> Fut,
            Fut: ::core::future::Future<
                Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
            >,
        {
            use #root::__rt::sql::FetcherPool as _;
            // The field name: `filter` / `order_by` take fields, not columns.
            let pk_col = match <Self as #root::__rt::core::Model>::SCHEMA.primary_key() {
                ::core::option::Option::Some(f) => f.name,
                ::core::option::Option::None => {
                    return ::core::result::Result::Ok(());
                }
            };
            // The largest PK seen, in the PK's own type; none before
            // the first batch.
            let key = ::std::format!("{}__gt", pk_col);
            let mut last_seen: ::core::option::Option<#root::__rt::core::SqlValue> =
                ::core::option::Option::None;
            loop {
                let mut qs = #root::__rt::query::QuerySet::<Self>::default();
                if let ::core::option::Option::Some(v) = last_seen.take() {
                    qs = qs.filter(key.as_str(), v);
                }
                let rows: ::std::vec::Vec<Self> = qs
                    .order_by(&[(pk_col, false)])
                    .limit(n)
                    .fetch(pool)
                    .await?;
                let len = rows.len() as i64;
                // Capture the last row's PK BEFORE moving rows
                // into the callback.
                let ::core::option::Option::Some(max_pk) =
                    rows.last().map(|r| r.__rustango_pk_value())
                else {
                    return ::core::result::Result::Ok(());
                };
                cb(rows).await?;
                if len < n {
                    return ::core::result::Result::Ok(());
                }
                last_seen = ::core::option::Option::Some(max_pk);
            }
        }

        /// Eloquent `Model::each(fn ($row) { ... }, $n)` —
        /// per-row callback companion to [`Self::chunk`].
        /// Streams every row in keyset-paginated batches of
        /// `batch` size, calling `cb` once per row.
        ///
        /// Inherits the keyset-paginated scan of
        /// [`Self::chunk_by_id`] (O(N) total).
        ///
        /// ```ignore
        /// Post::each(500, &pool, |p| async move {
        ///     reindex(p).await?;
        ///     Ok(())
        /// }).await?;
        /// ```
        ///
        /// Return `Err(...)` from the callback to abort
        /// iteration; the error bubbles up unchanged.
        pub async fn each<F, Fut>(
            batch: i64,
            pool: &#root::__rt::sql::Pool,
            mut cb: F,
        ) -> ::core::result::Result<(), #root::__rt::sql::ExecError>
        where
            F: ::core::ops::FnMut(Self) -> Fut,
            Fut: ::core::future::Future<
                Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
            >,
        {
            use #root::__rt::sql::FetcherPool as _;
            // The field name: `filter` / `order_by` take fields, not columns.
            let pk_col = match <Self as #root::__rt::core::Model>::SCHEMA.primary_key() {
                ::core::option::Option::Some(f) => f.name,
                ::core::option::Option::None => {
                    return ::core::result::Result::Ok(());
                }
            };
            let key = ::std::format!("{}__gt", pk_col);
            let mut last_seen: ::core::option::Option<#root::__rt::core::SqlValue> =
                ::core::option::Option::None;
            loop {
                let mut qs = #root::__rt::query::QuerySet::<Self>::default();
                if let ::core::option::Option::Some(v) = last_seen.take() {
                    qs = qs.filter(key.as_str(), v);
                }
                let rows: ::std::vec::Vec<Self> = qs
                    .order_by(&[(pk_col, false)])
                    .limit(batch)
                    .fetch(pool)
                    .await?;
                let len = rows.len() as i64;
                let ::core::option::Option::Some(max_pk) =
                    rows.last().map(|r| r.__rustango_pk_value())
                else {
                    return ::core::result::Result::Ok(());
                };
                for row in rows {
                    cb(row).await?;
                }
                if len < batch {
                    return ::core::result::Result::Ok(());
                }
                last_seen = ::core::option::Option::Some(max_pk);
            }
        }
    }
}

pub(crate) fn emit_where_basic(cx: &ModelCtx) -> TokenStream2 {
    let root = &cx.root;
    quote! {
        /// Fetch every row where `<col> = <val>`. Eloquent
        /// `Model::where($col, $val)->get()` parity.
        ///
        /// Thin wrapper over `QuerySet::<Self>::default()
        /// .filter(col, val).fetch(pool)`. For one row,
        /// use [`Self::first_where`]; for a chain that
        /// needs further `.filter()` / `.order_by()` /
        /// `.limit()`, drop down to `Self::query().filter(...)`
        /// directly.
        ///
        /// `val` accepts any value `Into<SqlValue>` so plain
        /// strings, ints, UUIDs, etc. all work.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_(
            col: &str,
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(col, val)
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> IN (vals)`. Eloquent
        /// `Model::whereIn($col, $vals)->get()` parity. Empty
        /// `vals` returns no rows (matches SQL's empty-IN
        /// semantics).
        ///
        /// `vals` accepts any iterable whose items are
        /// `Into<SqlValue>` — `Vec<i64>`, `&[&str]`, `[Uuid; N]`,
        /// etc.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_in<V>(
            col: &str,
            vals: impl ::core::iter::IntoIterator<Item = V>,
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
                vals.into_iter().map(::core::convert::Into::into).collect();
            if _values.is_empty() {
                return ::core::result::Result::Ok(::std::vec::Vec::new());
            }
            let _key = ::std::format!("{}__in", col);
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

        /// Fetch every row where `<col> NOT IN (vals)`. Eloquent
        /// `Model::whereNotIn($col, $vals)->get()` parity. Empty
        /// `vals` returns every row (matches SQL's empty-NOT-IN
        /// semantics — vacuously true for every row).
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`]; `ExecError::InListUnsplittable`
        /// when `vals` pass the backend's bind cap.
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_not_in<V>(
            col: &str,
            vals: impl ::core::iter::IntoIterator<Item = V>,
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
                vals.into_iter().map(::core::convert::Into::into).collect();
            if _values.is_empty() {
                return #root::__rt::query::QuerySet::<Self>::default()
                    .fetch(pool)
                    .await;
            }
            let _key = ::std::format!("{}__not_in", col);
            // A `NOT IN` cannot be split: past the bind cap it is refused.
            let _values = #root::__rt::sql::__rustango_one_in_list::<Self>(pool, _values)?;
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, #root::__rt::core::SqlValue::List(_values))
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> IS NULL`. Eloquent
        /// `Model::whereNull($col)->get()` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_null(
            col: &str,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__isnull", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, #root::__rt::core::SqlValue::Bool(true))
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> IS NOT NULL`. Eloquent
        /// `Model::whereNotNull($col)->get()` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_not_null(
            col: &str,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__isnull", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, #root::__rt::core::SqlValue::Bool(false))
                .fetch(pool)
                .await
        }

        /// Fetch up to `n` rows in random order. Eloquent
        /// `Model::inRandomOrder()->limit($n)->get()` /
        /// `Model::query()->inRandomOrder()->get()->take($n)`
        /// parity. **Performance caveat**: random ordering
        /// forces a full table scan + per-row random key sort;
        /// the optimizer cannot use an index. Prefer a
        /// `pk >= rand_offset LIMIT N` walk for huge tables.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn random_n(
            n: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            #root::__rt::query::QuerySet::<Self>::default()
                .order_random()
                .limit(n)
                .fetch(pool)
                .await
        }

        /// Fetch one row in random order. Eloquent
        /// `Model::inRandomOrder()->first()` parity. Same
        /// performance caveat as [`Self::random_n`].
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn random(
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::core::option::Option<Self>,
            #root::__rt::sql::ExecError,
        > {
            ::core::result::Result::Ok(
                Self::random_n(1, pool).await?.into_iter().next(),
            )
        }

        /// Fetch every row ordered ASC by `field`. Eloquent
        /// `Model::oldest($field)->get()` parity — the multi-row
        /// counterpart of [`Self::earliest`].
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn oldest(
            field: &str,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            #root::__rt::query::QuerySet::<Self>::default()
                .order_by(&[(field, false)])
                .fetch(pool)
                .await
        }

        /// Fetch every row ordered DESC by `field`. Eloquent
        /// `Model::latest($field)->get()` parity — the multi-row
        /// counterpart of [`Self::latest`].
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn newest(
            field: &str,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            #root::__rt::query::QuerySet::<Self>::default()
                .order_by(&[(field, true)])
                .fetch(pool)
                .await
        }
    }
}

pub(crate) fn emit_where_dates_text(cx: &ModelCtx) -> TokenStream2 {
    let root = &cx.root;
    quote! {
        /// Fetch every row where `EXTRACT(YEAR FROM <col>) = year`.
        /// Eloquent `Model::whereYear($col, $year)->get()` parity.
        /// Routes through the existing `__year` lookup suffix
        /// (issue #829).
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_year(
            col: &str,
            year: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__year", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, #root::__rt::core::SqlValue::I64(year))
                .fetch(pool)
                .await
        }

        /// Fetch every row where `EXTRACT(MONTH FROM <col>) = month`.
        /// Eloquent `Model::whereMonth($col, $m)->get()` parity.
        /// `month` is 1–12.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_month(
            col: &str,
            month: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__month", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, #root::__rt::core::SqlValue::I64(month))
                .fetch(pool)
                .await
        }

        /// Fetch every row where `EXTRACT(DAY FROM <col>) = day`.
        /// Eloquent `Model::whereDay($col, $d)->get()` parity.
        /// `day` is 1–31.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_day(
            col: &str,
            day: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__day", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, #root::__rt::core::SqlValue::I64(day))
                .fetch(pool)
                .await
        }

        /// Fetch every row where `EXTRACT(HOUR FROM <col>) = hour`.
        /// Eloquent `Model::whereHour($col, $h)->get()` parity.
        /// `hour` is 0–23.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_hour(
            col: &str,
            hour: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__hour", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, #root::__rt::core::SqlValue::I64(hour))
                .fetch(pool)
                .await
        }

        /// Fetch every row where `EXTRACT(MINUTE FROM <col>) = minute`.
        /// Eloquent `Model::whereMinute($col, $m)->get()` parity.
        /// `minute` is 0–59.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_minute(
            col: &str,
            minute: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__minute", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, #root::__rt::core::SqlValue::I64(minute))
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> LIKE <pattern>` —
        /// caller-supplied pattern (must include `%` / `_`
        /// wildcards manually). Eloquent `Model::whereLike`
        /// parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_like(
            col: &str,
            pattern: impl ::core::convert::Into<::std::string::String>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__like", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(
                    &_key,
                    #root::__rt::core::SqlValue::String(pattern.into()),
                )
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> ILIKE <pattern>` —
        /// case-insensitive LIKE (PG native, MySQL/SQLite
        /// emulated via `LOWER(col) LIKE LOWER(pattern)`).
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_ilike(
            col: &str,
            pattern: impl ::core::convert::Into<::std::string::String>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__ilike", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(
                    &_key,
                    #root::__rt::core::SqlValue::String(pattern.into()),
                )
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col>` starts with `prefix`
        /// (auto-appends `%`). Eloquent
        /// `whereLike("col", "$prefix%")` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_starts_with(
            col: &str,
            prefix: impl ::core::convert::Into<::std::string::String>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__startswith", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(
                    &_key,
                    #root::__rt::core::SqlValue::String(prefix.into()),
                )
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col>` ends with `suffix`
        /// (auto-prepends `%`). Eloquent
        /// `whereLike("col", "%$suffix")` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_ends_with(
            col: &str,
            suffix: impl ::core::convert::Into<::std::string::String>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__endswith", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(
                    &_key,
                    #root::__rt::core::SqlValue::String(suffix.into()),
                )
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col>` contains `substr`
        /// (auto-wraps with `%`).
        /// Eloquent `whereLike("col", "%$substr%")` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_contains(
            col: &str,
            substr: impl ::core::convert::Into<::std::string::String>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__contains", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(
                    &_key,
                    #root::__rt::core::SqlValue::String(substr.into()),
                )
                .fetch(pool)
                .await
        }
    }
}

pub(crate) fn emit_where_compare(cx: &ModelCtx) -> TokenStream2 {
    let root = &cx.root;
    quote! {
        /// Fetch every row where `<col> > val`. Eloquent
        /// `Model::where($col, ">", $val)->get()` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_gt(
            col: &str,
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__gt", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, val)
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> >= val`. Eloquent
        /// `Model::where($col, ">=", $val)->get()` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_gte(
            col: &str,
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__gte", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, val)
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> < val`. Eloquent
        /// `Model::where($col, "<", $val)->get()` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_lt(
            col: &str,
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__lt", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, val)
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> <= val`. Eloquent
        /// `Model::where($col, "<=", $val)->get()` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_lte(
            col: &str,
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__lte", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, val)
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> <> val`. Eloquent
        /// `Model::where($col, "!=", $val)->get()` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_ne(
            col: &str,
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__ne", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, val)
                .fetch(pool)
                .await
        }

        /// Fetch every row matching `<col> = val` for ANY of the
        /// listed columns. Eloquent `Model::whereAny($cols, $val)`
        /// parity. Empty `cols` returns no rows.
        ///
        /// Resolves each `&str` column to its SCHEMA-registered
        /// `&'static str` once and builds a single OR-composed
        /// `Q` expression (`col1 = ? OR col2 = ? OR …`).
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`]; `QueryError::UnknownField`
        /// when any column is not declared on the model.
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_any(
            cols: &[&str],
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            Self::__where_multi(cols, val, false, pool).await
        }

        /// Fetch every row matching `<col> = val` for ALL listed
        /// columns. Eloquent `Model::whereAll($cols, $val)` parity.
        /// Empty `cols` returns every row (vacuous AND).
        ///
        /// # Errors
        /// As [`Self::where_any`].
        pub async fn where_all(
            cols: &[&str],
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            Self::__where_multi(cols, val, true, pool).await
        }

        /// Internal: build a Q expression composing `cols` via
        /// AND (`all`) or OR (`!all`), then fetch. Backs
        /// `where_any` / `where_all`.
        #[doc(hidden)]
        pub async fn __where_multi(
            cols: &[&str],
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            all: bool,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            #root::__rt::sql::model_shortcuts::where_multi_pool::<Self>(cols, val, all, pool)
                .await
        }
    }
}

pub(crate) fn emit_paging_bulk_where(cx: &ModelCtx, runs: &BulkRuns) -> TokenStream2 {
    let root = &cx.root;
    let BulkRuns {
        bulk_delete_run,
        bulk_update_run,
        ..
    } = runs;
    quote! {
        /// Fetch up to `n` rows. Eloquent `Model::take($n)->get()`
        /// parity. PK-ordered
        /// is NOT guaranteed without an explicit `order_by` —
        /// drop into `Self::query()` for that.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn take(
            n: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            #root::__rt::query::QuerySet::<Self>::default()
                .limit(n)
                .fetch(pool)
                .await
        }

        /// Fetch the page-th window of `per_page` rows
        /// (1-indexed). Eloquent
        /// `Model::query()->forPage($page, $perPage)->get()`
        /// parity. The DB scans an `OFFSET (page - 1) * per_page
        /// LIMIT per_page`; for large offsets this is O(N) —
        /// prefer keyset pagination via PK on hot paths.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn for_page(
            page: i64,
            per_page: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _offset = #root::__rt::list_params::page_offset(page, per_page);
            #root::__rt::query::QuerySet::<Self>::default()
                .limit(per_page)
                .offset(_offset)
                .fetch(pool)
                .await
        }

        /// Eloquent `Model::paginate($per_page, $page)` — fetch
        /// one page of rows AND the total row count in one
        /// call. Returns `(rows, total)`. Two queries: a
        /// LIMIT/OFFSET SELECT for the page + a `SELECT COUNT(*)`
        /// for the total.
        ///
        /// Useful for paginated UIs that need both the visible
        /// rows AND a "Page X of Y" / total-count widget. For
        /// large tables prefer keyset pagination + cached count;
        /// every call to `paginate` re-counts the full table.
        ///
        /// Same 1-indexed `page` convention as [`Self::for_page`].
        ///
        /// # Errors
        /// As [`Self::for_page`] and [`Self::count`].
        pub async fn paginate(
            page: i64,
            per_page: i64,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            (::std::vec::Vec<Self>, i64),
            #root::__rt::sql::ExecError,
        > {
            // Route through the queryset rather than `Self::count`:
            // the `count` inherent method is suppressed on models
            // that declare a field named `count` (field/shortcut
            // collision guard), and `paginate` must still compile
            // for those models.
            let total = {
                use #root::__rt::sql::CounterPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .count(pool)
                    .await?
            };
            let rows = Self::for_page(page, per_page, pool).await?;
            ::core::result::Result::Ok((rows, total))
        }

        /// Bulk-update — set `set_col = set_val` on every row
        /// matching `where_col = where_val`. Returns affected row
        /// count. Eloquent
        /// `Model::where($where_col, $where_val)->update([$set_col => $set_val])`
        /// parity.
        ///
        /// For multi-column updates drop into the queryset
        /// builder: `Self::query().filter(...).update().set(...).set(...).execute_pool(&pool)`.
        ///
        /// # Errors
        /// As [`UpdaterPool::execute_pool`].
        ///
        /// [`UpdaterPool::execute_pool`]: rustango::sql::UpdaterPool::execute_pool
        pub async fn update_where(
            where_col: &str,
            where_val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            set_col: &str,
            set_val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            let _query = #root::__rt::query::QuerySet::<Self>::default()
                .filter(where_col, where_val)
                .update()
                .set(set_col, set_val)
                .compile()?;
            #bulk_update_run
        }

        /// Bulk-delete — remove every row matching
        /// `where_col = where_val`. Returns affected row count.
        /// Eloquent
        /// `Model::where($where_col, $where_val)->delete()` parity.
        ///
        /// # Errors
        /// As [`#root::sql::delete_pool`].
        pub async fn delete_where(
            where_col: &str,
            where_val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            let _query = #root::__rt::query::QuerySet::<Self>::default()
                .filter_op(where_col, #root::__rt::core::Op::Eq, where_val)
                .compile_delete()?;
            #bulk_delete_run
        }

        /// Bulk-update — set `set_col = set_val` on EVERY row of
        /// this model's table. **No WHERE clause** — use with
        /// care. Eloquent `Model::query()->update([$col => $val])`
        /// parity.
        ///
        /// Use for backfills, one-shot reset flows, etc. The
        /// returned count is rows affected.
        ///
        /// # Errors
        /// As [`UpdaterPool::execute_pool`].
        ///
        /// [`UpdaterPool::execute_pool`]: rustango::sql::UpdaterPool::execute_pool
        pub async fn update_all(
            set_col: &str,
            set_val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
            let _query = #root::__rt::query::QuerySet::<Self>::default()
                .update()
                .set(set_col, set_val)
                .compile()?;
            #bulk_update_run
        }

        /// Fetch every row where `<col> NOT LIKE <pattern>`.
        /// Eloquent `Model::whereNotLike` parity. Pattern is
        /// passed verbatim — caller controls `%` / `_`.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_not_like(
            col: &str,
            pattern: impl ::core::convert::Into<::std::string::String>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__not_like", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(
                    &_key,
                    #root::__rt::core::SqlValue::String(pattern.into()),
                )
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> NOT ILIKE <pattern>` —
        /// case-insensitive `NOT LIKE` (PG native, MySQL /
        /// SQLite emulated via `LOWER(col) NOT LIKE LOWER(pattern)`).
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_not_ilike(
            col: &str,
            pattern: impl ::core::convert::Into<::std::string::String>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__not_ilike", col);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(
                    &_key,
                    #root::__rt::core::SqlValue::String(pattern.into()),
                )
                .fetch(pool)
                .await
        }

        /// Fetch every row where `<col> NOT BETWEEN lo AND hi`.
        /// Eloquent `Model::whereNotBetween($col, [$lo, $hi])`
        /// parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_not_between(
            col: &str,
            lo: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            hi: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__not_between", col);
            let _vals = #root::__rt::core::SqlValue::List(::std::vec![
                ::core::convert::Into::into(lo),
                ::core::convert::Into::into(hi),
            ]);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, _vals)
                .fetch(pool)
                .await
        }
    }
}

pub(crate) fn emit_between_exists(cx: &ModelCtx, agg: &Aggregates) -> TokenStream2 {
    let root = &cx.root;
    let Aggregates {
        value_method,
        count_method,
        sum_method,
        avg_method,
        min_method,
        max_method,
        ..
    } = agg;
    quote! {
        /// Returns the SQL table name for this model. Eloquent
        /// `$model->getTable()` parity.
        #[must_use]
        pub fn table_name() -> &'static str {
            <Self as #root::__rt::core::Model>::SCHEMA.table
        }

        /// Returns the SQL column name of this model's primary
        /// key, or `None` when the model has no
        /// `#[rustango(primary_key)]`. Eloquent
        /// `$model->getKeyName()` parity.
        #[must_use]
        pub fn primary_key_column() -> ::core::option::Option<&'static str> {
            <Self as #root::__rt::core::Model>::SCHEMA
                .primary_key()
                .map(|f| f.column)
        }

        /// Fetch every row where `<col> BETWEEN lo AND hi`
        /// (inclusive on both ends — same as SQL). Eloquent
        /// `Model::whereBetween($col, [$lo, $hi])->get()` parity.
        ///
        /// # Errors
        /// As [`FetcherPool::fetch`].
        ///
        /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
        pub async fn where_between(
            col: &str,
            lo: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            hi: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::std::vec::Vec<Self>,
            #root::__rt::sql::ExecError,
        > {
            use #root::__rt::sql::FetcherPool as _;
            let _key = ::std::format!("{}__between", col);
            let _vals = #root::__rt::core::SqlValue::List(::std::vec![
                ::core::convert::Into::into(lo),
                ::core::convert::Into::into(hi),
            ]);
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(&_key, _vals)
                .fetch(pool)
                .await
        }

        /// Fetch the first row where `<col> = <val>`. Returns
        /// `Ok(None)` when no row matches. Eloquent
        /// `Model::firstWhere($col, $val)` parity.
        ///
        /// Thin wrapper over `QuerySet::<Self>::default()
        /// .filter(col, val).first(pool)`. Use this when you
        /// want one row identified by a non-PK column (e.g.
        /// `User::first_where_pool("email", "x@y.com", &pool)`).
        ///
        /// `val` accepts any value `Into<SqlValue>` so plain
        /// strings, ints, UUIDs, etc. all work.
        ///
        /// # Errors
        /// As `QuerySet::first`.
        pub async fn first_where(
            col: &str,
            val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::core::option::Option<Self>,
            #root::__rt::sql::ExecError,
        > {
            #root::__rt::query::QuerySet::<Self>::default()
                .filter(col, val)
                .first(pool)
                .await
        }

        #value_method

        /// Fetch the row with the largest non-NULL `field` value.
        /// Returns `Ok(None)` when the table is empty or every
        /// `field` is NULL. Thin wrapper over
        /// `QuerySet::<Self>::default().latest(field, pool)`.
        ///
        /// **Field name** is the Rust field ident as a string
        /// (not the SQL column). It is a runtime `&str`, so an
        /// unknown one compiles and surfaces as
        /// `ExecError::Query(QueryError::UnknownField)` when the
        /// query runs.
        ///
        /// # Errors
        /// As `QuerySet::latest`.
        pub async fn latest(
            field: &str,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::core::option::Option<Self>,
            #root::__rt::sql::ExecError,
        > {
            #root::__rt::query::QuerySet::<Self>::default()
                .latest(field, pool)
                .await
        }

        /// Sibling of [`Self::latest`]: fetches the row with the
        /// smallest non-NULL `field` value.
        ///
        /// # Errors
        /// As [`Self::latest`].
        pub async fn earliest(
            field: &str,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<
            ::core::option::Option<Self>,
            #root::__rt::sql::ExecError,
        > {
            #root::__rt::query::QuerySet::<Self>::default()
                .earliest(field, pool)
                .await
        }

        #count_method

        /// `true` when the table contains at least one row.
        /// Eloquent `Model::query()->exists()` parity. Thin wrapper
        /// over `QuerySet::<Self>::default().exists(pool)`.
        ///
        /// # Errors
        /// As [`ExistsPool::exists`].
        ///
        /// [`ExistsPool::exists`]: rustango::sql::ExistsPool::exists
        pub async fn exists(
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
            use #root::__rt::sql::ExistsPool as _;
            #root::__rt::query::QuerySet::<Self>::default()
                .exists(pool)
                .await
        }

        /// Inverse of [`Self::exists`] — returns `true` when
        /// the table has zero rows. Eloquent
        /// `Model::doesntExist()` parity.
        ///
        /// # Errors
        /// As [`Self::exists`].
        pub async fn doesnt_exist(
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
            Self::exists(pool).await.map(|e| !e)
        }

        /// Eloquent `Model::query()->whereKey($pk)->exists()` —
        /// `true` when a row with primary key `pk` exists in
        /// the table. Sugar over
        /// `QuerySet::<Self>::default().contains_pk(pool, pk)`.
        ///
        /// Differs from [`Self::exists`] (which checks "any row
        /// in the table") by checking a specific PK existence.
        /// Cheaper than `Self::find(pk, &pool).await?.is_some()`
        /// because the row is never materialized — the SQL is
        /// `SELECT COUNT(*) > 0 FROM <table> WHERE pk = ?`.
        ///
        /// # Errors
        /// As [`#root::sql::ExistsPool::contains_pk`].
        pub async fn contains_pk(
            pk: impl ::core::convert::Into<#root::__rt::core::SqlValue> + ::core::marker::Send,
            pool: &#root::__rt::sql::Pool,
        ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
            use #root::__rt::sql::ExistsPool as _;
            #root::__rt::query::QuerySet::<Self>::default()
                .contains_pk(pool, pk)
                .await
        }

        #sum_method
        #avg_method
        #min_method
        #max_method
    }
}

pub(crate) fn emit_manager_fns(cx: &ModelCtx) -> Vec<TokenStream2> {
    let ModelCtx {
        struct_name,
        manager_fns,
        ..
    } = *cx;
    let root = &cx.root;
    // Issue #289 / T2.6 — `#[rustango(manager_fn = "active")]` emits
    // extra `Self::<name>() -> QuerySet<Self>` accessors next to the
    // default `Self::objects()`. Each accessor returns a fresh
    // QuerySet that resolves any `impl <FooManagerExt> for QuerySet<Foo>`
    // methods the user defined.
    manager_fns
        .iter()
        .map(|fn_ident| {
            let model_name_str = struct_name.to_string();
            let fn_name_str = fn_ident.to_string();
            let doc = format!(
                "Custom-named QuerySet accessor for [`{model_name_str}`]. \
                 Generated by `#[rustango(manager_fn = \"{fn_name_str}\")]` — \
                 equivalent to `Self::objects()`. Chains with any \
                 `impl ... for QuerySet<{model_name_str}> {{ ... }}` \
                 extension methods."
            );
            quote! {
                #[doc = #doc]
                #[must_use]
                pub fn #fn_ident() -> #root::__rt::query::QuerySet<#struct_name> {
                    #root::__rt::query::QuerySet::new()
                }
            }
        })
        .collect()
}
