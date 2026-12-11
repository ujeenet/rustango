//! Hidden `macro_rules!` the derives emit through `__rt`. `#[macro_export]`
//! puts them at the crate root, so `$crate::__impl_*!` paths do not change.

// ---------------------------------------------------------------- per-backend macro support
//
// `#[derive(Model)]` always emits a call to each backend's `__impl_*!`. Each
// has two definitions gated on rustango's own backend feature: with it on the
// call expands to the real impl, with it off to nothing.
//
// A `cfg` in derived code would be checked against the app's features; these
// gates are checked here, so apps need no backend feature of their own.

#[doc(hidden)]
#[cfg(feature = "postgres")]
#[macro_export]
macro_rules! __impl_pg_from_row {
    ($struct:ty, |$row:ident| { $($body:tt)* }) => {
        impl<'r> $crate::sql::sqlx::FromRow<'r, $crate::sql::sqlx::postgres::PgRow>
            for $struct
        {
            fn from_row(
                $row: &'r $crate::sql::sqlx::postgres::PgRow,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self { $($body)* })
            }
        }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "postgres"))]
#[macro_export]
macro_rules! __impl_pg_from_row {
    ($struct:ty, |$row:ident| { $($body:tt)* }) => {};
}

#[doc(hidden)]
#[cfg(feature = "postgres")]
#[macro_export]
macro_rules! __impl_pg_aliased_row_decoder {
    ($struct:ty, |$row:ident, $prefix:ident| { $($body:tt)* }) => {
        impl $struct {
            #[doc(hidden)]
            pub fn __rustango_from_aliased_row(
                $row: &$crate::sql::sqlx::postgres::PgRow,
                $prefix: &str,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self { $($body)* })
            }
        }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "postgres"))]
#[macro_export]
macro_rules! __impl_pg_aliased_row_decoder {
    ($struct:ty, |$row:ident, $prefix:ident| { $($body:tt)* }) => {};
}

#[doc(hidden)]
#[cfg(feature = "postgres")]
#[macro_export]
macro_rules! __impl_pg_load_related {
    ($struct:ty, |$self_:ident, $row:ident, $field:ident, $alias:ident, $rest:ident, $next:ident| {
        $($arms:tt)*
    }) => {
        impl $crate::__rt::sql::LoadRelated for $struct {
            #[allow(unused_variables)]
            fn __rustango_load_related(
                &mut self,
                $row: &$crate::sql::sqlx::postgres::PgRow,
                $field: &str,
                $alias: &str,
            ) -> ::core::result::Result<bool, $crate::sql::sqlx::Error> {
                let $self_ = self;
                // Multi-hop `select_related("a__b__c")`: the arms match the
                // base FK on this model and stitch `$rest` onto the loaded
                // parent at the accumulated `$next` alias.
                let (__base, $rest): (&str, ::core::option::Option<&str>) =
                    match $field.split_once("__") {
                        ::core::option::Option::Some((b, r)) => (b, ::core::option::Option::Some(r)),
                        ::core::option::Option::None => ($field, ::core::option::Option::None),
                    };
                let $next: ::std::string::String = match $rest {
                    ::core::option::Option::Some(__r) => {
                        let __rb = __r.split_once("__").map(|(b, _)| b).unwrap_or(__r);
                        ::std::format!("{}__{}", $alias, __rb)
                    }
                    ::core::option::Option::None => ::std::string::String::new(),
                };
                match __base {
                    $($arms)*
                    _ => ::core::result::Result::Ok(false),
                }
            }
        }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "postgres"))]
#[macro_export]
macro_rules! __impl_pg_load_related {
    ($struct:ty, |$self_:ident, $row:ident, $field:ident, $alias:ident, $rest:ident, $next:ident| {
        $($arms:tt)*
    }) => {};
}

#[doc(hidden)]
#[cfg(feature = "mysql")]
#[macro_export]
macro_rules! __impl_my_from_row {
    // The caller passes its own `row` identifier so the function parameter
    // and the body's `row.try_get(...)` share one hygiene context. Without
    // it the body cannot see `$row` and name resolution fails.
    ($struct:ty, |$row:ident| { $($body:tt)* }) => {
        impl<'r> $crate::sql::sqlx::FromRow<'r, $crate::sql::sqlx::mysql::MySqlRow>
            for $struct
        {
            fn from_row(
                $row: &'r $crate::sql::sqlx::mysql::MySqlRow,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self { $($body)* })
            }
        }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "mysql"))]
#[macro_export]
macro_rules! __impl_my_from_row {
    ($struct:ty, |$row:ident| { $($body:tt)* }) => {};
}

// ---- select_related's aliased-row decoder for MySQL ----
//
// `Model::__rustango_from_aliased_row(row, prefix)` is the per-model helper
// the executor calls when decoding LEFT-JOINed columns into an FK target.
// This is its MySQL-typed twin, using the same hygiene pattern as above.

#[doc(hidden)]
#[cfg(feature = "mysql")]
#[macro_export]
macro_rules! __impl_my_aliased_row_decoder {
    ($struct:ty, |$row:ident, $prefix:ident| { $($body:tt)* }) => {
        impl $struct {
            #[doc(hidden)]
            pub fn __rustango_from_aliased_my_row(
                $row: &$crate::sql::sqlx::mysql::MySqlRow,
                $prefix: &str,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self { $($body)* })
            }
        }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "mysql"))]
#[macro_export]
macro_rules! __impl_my_aliased_row_decoder {
    ($struct:ty, |$row:ident, $prefix:ident| { $($body:tt)* }) => {};
}

// ---- LoadRelated for MySQL ----
//
// The MySQL twin of `__impl_pg_load_related!`, over `LoadRelatedMy`.

#[doc(hidden)]
#[cfg(feature = "mysql")]
#[macro_export]
macro_rules! __impl_my_load_related {
    // The arms mutate `self.<field>`, and `self` is hygiene-tracked like any
    // other identifier. So the caller passes `$self` explicitly; dropping it
    // gives "expected value, found module `self`" on the first FK arm.
    ($struct:ty, |$self_:ident, $row:ident, $field:ident, $alias:ident, $rest:ident, $next:ident| {
        $($arms:tt)*
    }) => {
        impl $crate::__rt::sql::LoadRelatedMy for $struct {
            #[allow(unused_variables)]
            fn __rustango_load_related_my(
                &mut self,
                $row: &$crate::sql::sqlx::mysql::MySqlRow,
                $field: &str,
                $alias: &str,
            ) -> ::core::result::Result<bool, $crate::sql::sqlx::Error> {
                let $self_ = self;
                // Split the multi-hop path: the arms match the base FK on
                // this model and recurse on `$rest` at the `$next` alias.
                let (__base, $rest): (&str, ::core::option::Option<&str>) =
                    match $field.split_once("__") {
                        ::core::option::Option::Some((b, r)) => (b, ::core::option::Option::Some(r)),
                        ::core::option::Option::None => ($field, ::core::option::Option::None),
                    };
                let $next: ::std::string::String = match $rest {
                    ::core::option::Option::Some(__r) => {
                        let __rb = __r.split_once("__").map(|(b, _)| b).unwrap_or(__r);
                        ::std::format!("{}__{}", $alias, __rb)
                    }
                    ::core::option::Option::None => ::std::string::String::new(),
                };
                match __base {
                    $($arms)*
                    _ => ::core::result::Result::Ok(false),
                }
            }
        }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "mysql"))]
#[macro_export]
macro_rules! __impl_my_load_related {
    ($struct:ty, |$self_:ident, $row:ident, $field:ident, $alias:ident, $rest:ident, $next:ident| {
        $($arms:tt)*
    }) => {};
}

// ---- SQLite counterparts to the three MySQL macros above ----
//
// Same pattern, gated on `sqlite` instead of `mysql`. The proc-macro always
// emits a call to each; these collapse to nothing when the feature is off.

#[doc(hidden)]
#[cfg(feature = "sqlite")]
#[macro_export]
macro_rules! __impl_sqlite_from_row {
    ($struct:ty, |$row:ident| { $($body:tt)* }) => {
        impl<'r> $crate::sql::sqlx::FromRow<'r, $crate::sql::sqlx::sqlite::SqliteRow>
            for $struct
        {
            fn from_row(
                $row: &'r $crate::sql::sqlx::sqlite::SqliteRow,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self { $($body)* })
            }
        }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "sqlite"))]
#[macro_export]
macro_rules! __impl_sqlite_from_row {
    ($struct:ty, |$row:ident| { $($body:tt)* }) => {};
}

#[doc(hidden)]
#[cfg(feature = "sqlite")]
#[macro_export]
macro_rules! __impl_sqlite_aliased_row_decoder {
    ($struct:ty, |$row:ident, $prefix:ident| { $($body:tt)* }) => {
        impl $struct {
            #[doc(hidden)]
            pub fn __rustango_from_aliased_sqlite_row(
                $row: &$crate::sql::sqlx::sqlite::SqliteRow,
                $prefix: &str,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self { $($body)* })
            }
        }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "sqlite"))]
#[macro_export]
macro_rules! __impl_sqlite_aliased_row_decoder {
    ($struct:ty, |$row:ident, $prefix:ident| { $($body:tt)* }) => {};
}

#[doc(hidden)]
#[cfg(feature = "sqlite")]
#[macro_export]
macro_rules! __impl_sqlite_load_related {
    ($struct:ty, |$self_:ident, $row:ident, $field:ident, $alias:ident, $rest:ident, $next:ident| {
        $($arms:tt)*
    }) => {
        impl $crate::__rt::sql::LoadRelatedSqlite for $struct {
            #[allow(unused_variables)]
            fn __rustango_load_related_sqlite(
                &mut self,
                $row: &$crate::sql::sqlx::sqlite::SqliteRow,
                $field: &str,
                $alias: &str,
            ) -> ::core::result::Result<bool, $crate::sql::sqlx::Error> {
                let $self_ = self;
                // Split the multi-hop path (see the PG twin).
                let (__base, $rest): (&str, ::core::option::Option<&str>) =
                    match $field.split_once("__") {
                        ::core::option::Option::Some((b, r)) => (b, ::core::option::Option::Some(r)),
                        ::core::option::Option::None => ($field, ::core::option::Option::None),
                    };
                let $next: ::std::string::String = match $rest {
                    ::core::option::Option::Some(__r) => {
                        let __rb = __r.split_once("__").map(|(b, _)| b).unwrap_or(__r);
                        ::std::format!("{}__{}", $alias, __rb)
                    }
                    ::core::option::Option::None => ::std::string::String::new(),
                };
                match __base {
                    $($arms)*
                    _ => ::core::result::Result::Ok(false),
                }
            }
        }
    };
}

#[doc(hidden)]
#[cfg(not(feature = "sqlite"))]
#[macro_export]
macro_rules! __impl_sqlite_load_related {
    ($struct:ty, |$self_:ident, $row:ident, $field:ident, $alias:ident, $rest:ident, $next:ident| {
        $($arms:tt)*
    }) => {};
}

// ---- sqlx Type + Decode for a type stored as text ----
//
// One body for `Cast<C>` and every `TextEnum`: decode the cell as `&str`,
// then convert. `Type` defers to `String`, so VARCHAR and TEXT both read.
// Each backend arm collapses to nothing when its feature is off.

#[doc(hidden)]
#[macro_export]
macro_rules! __text_column_impls {
    ([$($g:tt)*] $ty:ty, |$s:ident| $conv:expr) => {
        $crate::__text_column_impls_pg!([$($g)*] $ty, |$s| $conv);
        $crate::__text_column_impls_my!([$($g)*] $ty, |$s| $conv);
        $crate::__text_column_impls_sqlite!([$($g)*] $ty, |$s| $conv);
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __text_column_impls_for {
    ($db:ty; [$($g:tt)*] $ty:ty, |$s:ident| $conv:expr) => {
        impl<'r, $($g)*> $crate::sql::sqlx::Decode<'r, $db> for $ty {
            fn decode(
                value: <$db as $crate::sql::sqlx::Database>::ValueRef<'r>,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::error::BoxDynError> {
                let $s: &str = <&'r str as $crate::sql::sqlx::Decode<'r, $db>>::decode(value)?;
                $conv.map_err(|e| ::std::boxed::Box::new(e) as $crate::sql::sqlx::error::BoxDynError)
            }
        }

        impl<$($g)*> $crate::sql::sqlx::Type<$db> for $ty {
            fn type_info() -> <$db as $crate::sql::sqlx::Database>::TypeInfo {
                <::std::string::String as $crate::sql::sqlx::Type<$db>>::type_info()
            }

            fn compatible(ty: &<$db as $crate::sql::sqlx::Database>::TypeInfo) -> bool {
                <::std::string::String as $crate::sql::sqlx::Type<$db>>::compatible(ty)
            }
        }
    };
}

#[doc(hidden)]
#[cfg(feature = "postgres")]
#[macro_export]
macro_rules! __text_column_impls_pg {
    ([$($g:tt)*] $ty:ty, |$s:ident| $conv:expr) => {
        $crate::__text_column_impls_for!($crate::sql::sqlx::Postgres; [$($g)*] $ty, |$s| $conv);
    };
}

#[doc(hidden)]
#[cfg(not(feature = "postgres"))]
#[macro_export]
macro_rules! __text_column_impls_pg {
    ([$($g:tt)*] $ty:ty, |$s:ident| $conv:expr) => {};
}

#[doc(hidden)]
#[cfg(feature = "mysql")]
#[macro_export]
macro_rules! __text_column_impls_my {
    ([$($g:tt)*] $ty:ty, |$s:ident| $conv:expr) => {
        $crate::__text_column_impls_for!($crate::sql::sqlx::MySql; [$($g)*] $ty, |$s| $conv);
    };
}

#[doc(hidden)]
#[cfg(not(feature = "mysql"))]
#[macro_export]
macro_rules! __text_column_impls_my {
    ([$($g:tt)*] $ty:ty, |$s:ident| $conv:expr) => {};
}

#[doc(hidden)]
#[cfg(feature = "sqlite")]
#[macro_export]
macro_rules! __text_column_impls_sqlite {
    ([$($g:tt)*] $ty:ty, |$s:ident| $conv:expr) => {
        $crate::__text_column_impls_for!($crate::sql::sqlx::Sqlite; [$($g)*] $ty, |$s| $conv);
    };
}

#[doc(hidden)]
#[cfg(not(feature = "sqlite"))]
#[macro_export]
macro_rules! __text_column_impls_sqlite {
    ([$($g:tt)*] $ty:ty, |$s:ident| $conv:expr) => {};
}
