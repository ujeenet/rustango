//! Hidden `macro_rules!` the derives emit through `__rt`. `#[macro_export]`
//! puts them at the crate root, so `$crate::__impl_*!` paths do not change.

// ---------------------------------------------------------------- per-backend macro support
//
// A `cfg` in code a derive or an exported macro writes is checked against the
// calling crate's features. These three pass their tokens through only when
// rustango itself has the backend, so apps need no backend feature.

#[doc(hidden)]
#[cfg(feature = "postgres")]
#[macro_export]
macro_rules! __if_pg {
    ($($t:tt)*) => { $($t)* };
}

#[doc(hidden)]
#[cfg(not(feature = "postgres"))]
#[macro_export]
macro_rules! __if_pg {
    ($($t:tt)*) => {};
}

#[doc(hidden)]
#[cfg(feature = "mysql")]
#[macro_export]
macro_rules! __if_my {
    ($($t:tt)*) => { $($t)* };
}

#[doc(hidden)]
#[cfg(not(feature = "mysql"))]
#[macro_export]
macro_rules! __if_my {
    ($($t:tt)*) => {};
}

#[doc(hidden)]
#[cfg(feature = "sqlite")]
#[macro_export]
macro_rules! __if_sqlite {
    ($($t:tt)*) => { $($t)* };
}

#[doc(hidden)]
#[cfg(not(feature = "sqlite"))]
#[macro_export]
macro_rules! __if_sqlite {
    ($($t:tt)*) => {};
}

// ---- row decoding, one body per kind ----
//
// `#[derive(Model)]` calls each backend's `__impl_*!`; those gate through
// `__if_*!` and forward to the shared body. The caller passes its own `row`,
// `prefix` and receiver identifiers so the body's tokens and the fn
// parameters share one hygiene context.

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_from_row_for {
    ($row_ty:ty, $at:ident $(, $types:ident)?;
     $struct:ty, |$row:ident| { $($body:tt)* }
     at |$pos:ident| { $($at_body:tt)* }
     $(types [ $($check:expr),* ])?) => {
        impl<'r> $crate::sql::sqlx::FromRow<'r, $row_ty> for $struct {
            fn from_row(
                $row: &'r $row_ty,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self { $($body)* })
            }
        }

        impl $struct {
            /// `from_row` reading field `i` from column `i`.
            #[doc(hidden)]
            #[allow(unused_variables)]
            pub fn $at(
                $row: &$row_ty,
                $pos: $crate::__rt::sql::ByPosition,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self { $($at_body)* })
            }

            $(
            /// Whether each column the by-position decoder reads takes its field's type.
            #[doc(hidden)]
            #[allow(unused_variables)]
            pub fn $types($row: &$row_ty) -> bool {
                true $(&& $check)*
            }
            )?
        }
    };
}

/// `select_related`'s decoder for an FK target: reads the columns aliased
/// `{prefix}__{col}`.
#[doc(hidden)]
#[macro_export]
macro_rules! __impl_aliased_row_decoder_for {
    ($row_ty:ty, $decode:ident; $struct:ty, |$row:ident, $prefix:ident| { $($body:tt)* }) => {
        impl $struct {
            #[doc(hidden)]
            pub fn $decode(
                $row: &$row_ty,
                $prefix: &str,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                ::core::result::Result::Ok(Self { $($body)* })
            }
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_load_related_for {
    // The arms mutate `self.<field>`, and `self` is hygiene-tracked like any
    // other identifier, so the caller names the receiver `$self_`.
    ($trait_:path, $method:ident, $schema:ident, $at:ident, $own_at:ident
     $([types $types:ident = $own_types:ident])?, $row_ty:ty;
     $struct:ty, |$self_:ident, $row:ident, $field:ident, $alias:ident, $rest:ident, $next:ident| {
        $($arms:tt)*
    }) => {
        impl $trait_ for $struct {
            fn $schema() -> ::core::option::Option<&'static $crate::__rt::core::ModelSchema> {
                ::core::option::Option::Some(<Self as $crate::__rt::core::Model>::SCHEMA)
            }

            fn $at(
                row: &$row_ty,
                at: $crate::__rt::sql::ByPosition,
            ) -> ::core::result::Result<Self, $crate::sql::sqlx::Error> {
                Self::$own_at(row, at)
            }

            $(
            fn $types(row: &$row_ty) -> bool {
                Self::$own_types(row)
            }
            )?

            #[allow(unused_variables)]
            fn $method(
                &mut self,
                $row: &$row_ty,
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
#[macro_export]
macro_rules! __impl_pg_from_row {
    ($($t:tt)*) => {
        $crate::__if_pg! {
            $crate::__impl_from_row_for!(
                $crate::sql::sqlx::postgres::PgRow, __rustango_decode_at_pg, __rustango_types_at_pg; $($t)*
            );
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_my_from_row {
    ($($t:tt)*) => {
        $crate::__if_my! {
            $crate::__impl_from_row_for!(
                $crate::sql::sqlx::mysql::MySqlRow, __rustango_decode_at_my, __rustango_types_at_my; $($t)*
            );
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_sqlite_from_row {
    ($($t:tt)*) => {
        $crate::__if_sqlite! {
            $crate::__impl_from_row_for!(
                $crate::sql::sqlx::sqlite::SqliteRow, __rustango_decode_at_sqlite; $($t)*
            );
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_pg_aliased_row_decoder {
    ($($t:tt)*) => {
        $crate::__if_pg! {
            $crate::__impl_aliased_row_decoder_for!(
                $crate::sql::sqlx::postgres::PgRow, __rustango_from_aliased_row; $($t)*
            );
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_my_aliased_row_decoder {
    ($($t:tt)*) => {
        $crate::__if_my! {
            $crate::__impl_aliased_row_decoder_for!(
                $crate::sql::sqlx::mysql::MySqlRow, __rustango_from_aliased_my_row; $($t)*
            );
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_sqlite_aliased_row_decoder {
    ($($t:tt)*) => {
        $crate::__if_sqlite! {
            $crate::__impl_aliased_row_decoder_for!(
                $crate::sql::sqlx::sqlite::SqliteRow, __rustango_from_aliased_sqlite_row; $($t)*
            );
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_pg_load_related {
    ($($t:tt)*) => {
        $crate::__if_pg! {
            $crate::__impl_load_related_for!(
                $crate::__rt::sql::LoadRelated, __rustango_load_related,
                __rustango_decode_schema, __rustango_from_row_at, __rustango_decode_at_pg
                [types __rustango_types_at = __rustango_types_at_pg],
                $crate::sql::sqlx::postgres::PgRow; $($t)*
            );
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_my_load_related {
    ($($t:tt)*) => {
        $crate::__if_my! {
            $crate::__impl_load_related_for!(
                $crate::__rt::sql::LoadRelatedMy, __rustango_load_related_my,
                __rustango_decode_schema_my, __rustango_from_row_at_my, __rustango_decode_at_my
                [types __rustango_types_at_my = __rustango_types_at_my],
                $crate::sql::sqlx::mysql::MySqlRow; $($t)*
            );
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __impl_sqlite_load_related {
    ($($t:tt)*) => {
        $crate::__if_sqlite! {
            $crate::__impl_load_related_for!(
                $crate::__rt::sql::LoadRelatedSqlite, __rustango_load_related_sqlite,
                __rustango_decode_schema_sqlite, __rustango_from_row_at_sqlite, __rustango_decode_at_sqlite,
                $crate::sql::sqlx::sqlite::SqliteRow; $($t)*
            );
        }
    };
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
        $crate::__if_pg! {
            $crate::__text_column_impls_for!($crate::sql::sqlx::Postgres; [$($g)*] $ty, |$s| $conv);
        }
        $crate::__if_my! {
            $crate::__text_column_impls_for!($crate::sql::sqlx::MySql; [$($g)*] $ty, |$s| $conv);
        }
        $crate::__if_sqlite! {
            $crate::__text_column_impls_for!($crate::sql::sqlx::Sqlite; [$($g)*] $ty, |$s| $conv);
        }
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
