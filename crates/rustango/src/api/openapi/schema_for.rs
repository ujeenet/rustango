//! The `OpenApiSchema` trait, with impls for primitives, std types,
//! chrono dates and times, uuid, `rust_decimal::Decimal`, the
//! `sql` column wrappers and `serde_json::Value`.
//!
//! With the `openapi` feature on, `#[derive(Serializer)]` implements
//! this trait for your serializer. That impl walks the fields and
//! builds a [`Schema::object`], looking up each field's schema
//! through this trait. Primitive fields need nothing from you,
//! because of the impls below.
//!
//! ## Your own types
//!
//! Implement [`OpenApiSchema`] for any other field type you use:
//!
//! ```ignore
//! struct Money { cents: i64 }
//!
//! impl rustango::api::openapi::OpenApiSchema for Money {
//!     fn openapi_schema() -> rustango::api::openapi::Schema {
//!         rustango::api::openapi::Schema::integer()
//!             .description("amount in cents")
//!     }
//! }
//! ```

use crate::core::TextEnum;
use chrono::DateTime;
use std::collections::{BTreeMap, HashMap};
use std::marker::PhantomData;

use indexmap::IndexMap;

use super::Schema;

/// Maps a Rust type to its JSON Schema fragment.
///
/// `#[derive(Serializer)]` implements it for serializer structs when
/// the `openapi` feature is on. Implement it yourself for any other
/// field type.
pub trait OpenApiSchema {
    /// The schema for this type's JSON form.
    fn openapi_schema() -> Schema;

    /// The schema inside a list or a map, where nothing else says that an
    /// `Option` may be null.
    #[doc(hidden)]
    fn item_schema() -> Schema {
        Self::openapi_schema()
    }
}

impl Schema {
    /// Get a type's schema without importing the trait:
    /// `Schema::for_serializer::<MySerializer>()`.
    #[must_use]
    pub fn for_serializer<S: OpenApiSchema>() -> Schema {
        S::openapi_schema()
    }
}

// =====================================================================
// Primitives
// =====================================================================

macro_rules! impl_int {
    ($($t:ty => $fmt:literal),* $(,)?) => {
        $(
            impl OpenApiSchema for $t {
                fn openapi_schema() -> Schema {
                    let mut s = Schema::integer();
                    s.format = Some($fmt.into());
                    s
                }
            }
        )*
    };
}

impl_int!(
    i8 => "int32",
    i16 => "int32",
    i32 => "int32",
    i64 => "int64",
    isize => "int64",
    u8 => "int32",
    u16 => "int32",
    u32 => "int64",
    u64 => "int64",
    usize => "int64",
);

impl OpenApiSchema for f32 {
    fn openapi_schema() -> Schema {
        let mut s = Schema::number();
        s.format = Some("float".into());
        s
    }
}
impl OpenApiSchema for f64 {
    fn openapi_schema() -> Schema {
        let mut s = Schema::number();
        s.format = Some("double".into());
        s
    }
}

impl OpenApiSchema for bool {
    fn openapi_schema() -> Schema {
        Schema::boolean()
    }
}

impl OpenApiSchema for String {
    fn openapi_schema() -> Schema {
        Schema::string()
    }
}
impl OpenApiSchema for &str {
    fn openapi_schema() -> Schema {
        Schema::string()
    }
}
impl OpenApiSchema for char {
    fn openapi_schema() -> Schema {
        Schema::string().min_length(1).max_length(1)
    }
}

// =====================================================================
// Containers: Option, Vec, Box and friends forward to the inner type
// =====================================================================

impl<T: OpenApiSchema> OpenApiSchema for Option<T> {
    /// `Option<T>` gives the inner schema unchanged. The macro adds
    /// `.nullable()` at the property, so doing it here would mark it
    /// twice.
    fn openapi_schema() -> Schema {
        T::openapi_schema()
    }

    fn item_schema() -> Schema {
        T::openapi_schema().nullable()
    }
}

impl<T: OpenApiSchema> OpenApiSchema for Vec<T> {
    fn openapi_schema() -> Schema {
        Schema::array_of(T::item_schema())
    }
}

impl<T: OpenApiSchema, const N: usize> OpenApiSchema for [T; N] {
    fn openapi_schema() -> Schema {
        Schema::array_of(T::item_schema())
    }
}

impl<T: OpenApiSchema> OpenApiSchema for &[T] {
    fn openapi_schema() -> Schema {
        Schema::array_of(T::item_schema())
    }
}

impl<T: OpenApiSchema> OpenApiSchema for Box<T> {
    fn openapi_schema() -> Schema {
        T::openapi_schema()
    }
}

impl<T: OpenApiSchema> OpenApiSchema for std::sync::Arc<T> {
    fn openapi_schema() -> Schema {
        T::openapi_schema()
    }
}

/// `Auto<T>` holds a value the database assigns, from `SERIAL`,
/// `gen_random_uuid()` or a column default. A client never sends it
/// on create, but it is always there on read, so the schema is just
/// `T`'s.
impl<T: OpenApiSchema> OpenApiSchema for crate::sql::Auto<T> {
    fn openapi_schema() -> Schema {
        T::openapi_schema()
    }
}

/// A foreign key is documented as its key's type — an
/// `integer`, not an object — which is what the endpoint accepts and
/// returns.
impl<T, K: OpenApiSchema, On> OpenApiSchema for crate::sql::ForeignKey<T, K, On> {
    fn openapi_schema() -> Schema {
        K::openapi_schema()
    }
}

// The PG column wrappers serialize as their inner JSON shape.
impl<T: OpenApiSchema> OpenApiSchema for crate::sql::Array<T> {
    fn openapi_schema() -> Schema {
        Schema::array_of(T::item_schema())
    }
}

impl OpenApiSchema for crate::sql::HStore {
    fn openapi_schema() -> Schema {
        BTreeMap::<String, Option<String>>::openapi_schema()
    }
}

impl OpenApiSchema for crate::sql::Vector {
    fn openapi_schema() -> Schema {
        Vec::<f32>::openapi_schema()
    }
}

/// serde writes `{ "x", "y", "srid" }`; `srid` defaults to 4326 on input.
impl OpenApiSchema for crate::sql::Point {
    fn openapi_schema() -> Schema {
        Schema::object()
            .property("x", f64::openapi_schema())
            .property("y", f64::openapi_schema())
            .property("srid", u32::openapi_schema())
            .required(["x", "y"])
    }
}

impl<V: OpenApiSchema> OpenApiSchema for HashMap<String, V> {
    fn openapi_schema() -> Schema {
        let mut s = Schema::object();
        s.additional_properties = Some(Box::new(V::item_schema()));
        s
    }
}

impl<V: OpenApiSchema> OpenApiSchema for BTreeMap<String, V> {
    fn openapi_schema() -> Schema {
        let mut s = Schema::object();
        s.additional_properties = Some(Box::new(V::item_schema()));
        s
    }
}

impl<V: OpenApiSchema> OpenApiSchema for IndexMap<String, V> {
    fn openapi_schema() -> Schema {
        let mut s = Schema::object();
        s.additional_properties = Some(Box::new(V::item_schema()));
        s
    }
}

// =====================================================================
// chrono, uuid, rust_decimal and serde_json, which are always compiled in
// =====================================================================

impl OpenApiSchema for DateTime<chrono::Utc> {
    fn openapi_schema() -> Schema {
        Schema::datetime()
    }
}
impl OpenApiSchema for DateTime<chrono::FixedOffset> {
    fn openapi_schema() -> Schema {
        Schema::datetime()
    }
}
impl OpenApiSchema for chrono::NaiveDateTime {
    fn openapi_schema() -> Schema {
        Schema::datetime()
    }
}
impl OpenApiSchema for chrono::NaiveDate {
    fn openapi_schema() -> Schema {
        Schema::date()
    }
}
impl OpenApiSchema for chrono::NaiveTime {
    fn openapi_schema() -> Schema {
        Schema::time()
    }
}

impl OpenApiSchema for uuid::Uuid {
    fn openapi_schema() -> Schema {
        Schema::uuid()
    }
}

/// rust_decimal's serde writes a string, so no precision is lost.
impl OpenApiSchema for rust_decimal::Decimal {
    fn openapi_schema() -> Schema {
        Schema::decimal()
    }
}

impl OpenApiSchema for serde_json::Value {
    /// Any JSON at all.
    fn openapi_schema() -> Schema {
        Schema::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn type_of<T: OpenApiSchema>() -> Value {
        serde_json::to_value(T::openapi_schema()).unwrap()
    }

    #[test]
    fn primitives_map_to_correct_types_and_formats() {
        assert_eq!(type_of::<i32>()["type"], "integer");
        assert_eq!(type_of::<i32>()["format"], "int32");
        assert_eq!(type_of::<i64>()["format"], "int64");
        assert_eq!(type_of::<u32>()["format"], "int64");
        assert_eq!(type_of::<f32>()["format"], "float");
        assert_eq!(type_of::<f64>()["format"], "double");
        assert_eq!(type_of::<bool>()["type"], "boolean");
        assert_eq!(type_of::<String>()["type"], "string");
        assert_eq!(type_of::<char>()["minLength"], 1);
    }

    #[test]
    fn vec_becomes_array() {
        let v = type_of::<Vec<String>>();
        assert_eq!(v["type"], "array");
        assert_eq!(v["items"]["type"], "string");
    }

    #[test]
    fn nested_vec_of_vec() {
        let v = type_of::<Vec<Vec<i32>>>();
        assert_eq!(v["type"], "array");
        assert_eq!(v["items"]["type"], "array");
        assert_eq!(v["items"]["items"]["type"], "integer");
    }

    #[test]
    fn option_passes_through_inner() {
        // The macro adds `.nullable()` at the property, so the inner
        // schema comes back unchanged.
        let v = type_of::<Option<String>>();
        assert_eq!(v["type"], "string");
        assert!(v.get("nullable").is_none());
    }

    #[test]
    fn hashmap_string_to_t_uses_additional_properties() {
        let v = type_of::<HashMap<String, i64>>();
        assert_eq!(v["type"], "object");
        assert_eq!(v["additionalProperties"]["type"], "integer");
    }

    #[test]
    fn an_option_inside_a_list_or_a_map_is_nullable() {
        let nullable = serde_json::json!(["string", "null"]);
        assert_eq!(type_of::<Vec<Option<String>>>()["items"]["type"], nullable);
        for map in [
            type_of::<HashMap<String, Option<String>>>(),
            type_of::<crate::sql::HStore>(),
        ] {
            assert_eq!(map["additionalProperties"]["type"], nullable, "{map}");
        }
    }

    #[test]
    fn chrono_datetime_uses_date_time_format() {
        let v = type_of::<DateTime<chrono::Utc>>();
        assert_eq!(v["type"], "string");
        assert_eq!(v["format"], "date-time");
    }

    #[test]
    fn chrono_naivedate_uses_date_format() {
        let v = type_of::<chrono::NaiveDate>();
        assert_eq!(v["format"], "date");
    }

    #[test]
    fn uuid_uses_uuid_format() {
        let v = type_of::<uuid::Uuid>();
        assert_eq!(v["format"], "uuid");
    }

    #[test]
    fn json_value_is_unconstrained() {
        let v = type_of::<Value>();
        assert!(v.as_object().map_or(true, |o| o.is_empty()));
    }

    #[test]
    fn box_and_arc_pass_through() {
        assert_eq!(type_of::<Box<i32>>()["type"], "integer");
        assert_eq!(type_of::<std::sync::Arc<bool>>()["type"], "boolean");
    }

    #[test]
    fn schema_for_serializer_works_with_any_impl() {
        struct Custom;
        impl OpenApiSchema for Custom {
            fn openapi_schema() -> Schema {
                Schema::string().description("custom")
            }
        }
        let s = Schema::for_serializer::<Custom>();
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "string");
        assert_eq!(v["description"], "custom");
    }
}

/// The schema of one serializer field, for the `Serializer` derive. Method
/// lookup tries [`FromSchema`] first, so an enum with its own
/// [`OpenApiSchema`] keeps it and any other `TextEnum` lists its names.
#[doc(hidden)]
pub struct SchemaOf<T>(PhantomData<T>);

impl<T> SchemaOf<T> {
    pub const NEW: Self = Self(PhantomData);
}

#[doc(hidden)]
pub trait FromSchema {
    fn field_schema(&self) -> Schema;
}

impl<T: OpenApiSchema> FromSchema for SchemaOf<T> {
    fn field_schema(&self) -> Schema {
        T::openapi_schema()
    }
}

#[doc(hidden)]
pub trait FromTextEnum {
    fn field_schema(&self) -> Schema;
}

impl<T: TextEnum> FromTextEnum for &SchemaOf<T> {
    fn field_schema(&self) -> Schema {
        Schema::string().enum_(T::VARIANTS.iter().map(|(_, stored, _)| *stored))
    }
}

impl<T: TextEnum> FromTextEnum for &SchemaOf<Option<T>> {
    fn field_schema(&self) -> Schema {
        (&SchemaOf::<T>::NEW).field_schema()
    }
}
