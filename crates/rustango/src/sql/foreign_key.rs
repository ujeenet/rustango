//! `ForeignKey<T, K, On>` — lazy-loaded parent reference.
//!
//! `K` is the key type (default `i64`); `On` names the target column:
//! [`Pk`] (default) or `rustango::col!(Target::field)` for a unique column.
//!
//! ```ignore
//! #[derive(Model)]
//! struct Comment {
//!     #[rustango(primary_key)] id: Auto<i64>,
//!     author: ForeignKey<User>,                                  // users.id
//!     country: ForeignKey<Country, String, rustango::col!(Country::code)>,
//! }
//! ```
//!
//! A fetched row holds only the key; `.get(&pool)` loads and caches the
//! parent, `select_related` fills it in the same query. Writes always use
//! the key. Equality and hashing compare keys only.
//!
//! Supported `K`: `i16`, `i32`, `i64`, `String`, `Uuid`, `bool`, `f32`,
//! `f64`, `chrono::NaiveDate`, `chrono::DateTime<Utc>`; `K` is the target
//! column's type (`i32` for an `Auto<i32>` key).

#[cfg(feature = "mysql")]
use super::FlatScalar;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;

use crate::core::{FkTarget, Model, Op, Pk, SqlValue};
use crate::query::QuerySet;

use super::{ExecError, UnsavedRow};

/// Lazy-loaded reference to a parent row. See module docs.
///
/// The key type must be the target column's, checked at the model. The
/// first block compiles; a `String` key to an `i64` primary key, an `i64`
/// key to a text column, `on = "…"` on a `ForeignKey` field, the default
/// `i64` key to an `i32` primary key, and `col!` on a column that is not
/// `unique` do not.
/// ```
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_country")]
/// # pub struct Country {
/// #     #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>,
/// #     #[rustango(max_length = 2, unique)] pub code: String,
/// # }
/// #[derive(Clone, rustango::Model)]
/// #[rustango(table = "doc_city")]
/// pub struct City {
///     #[rustango(primary_key)]
///     pub id: rustango::sql::Auto<i64>,
///     #[rustango(related_name = "+")]
///     pub country: rustango::sql::ForeignKey<Country>,
///     #[rustango(max_length = 2)]
///     pub country_code: rustango::sql::ForeignKey<Country, String, rustango::col!(Country::code)>,
/// }
/// # fn main() {}
/// ```
/// ```compile_fail,E0277
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_country")]
/// # pub struct Country {
/// #     #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>,
/// #     #[rustango(max_length = 2, unique)] pub code: String,
/// # }
/// #[derive(Clone, rustango::Model)]
/// #[rustango(table = "doc_city")]
/// pub struct City {
///     #[rustango(primary_key)]
///     pub id: rustango::sql::Auto<i64>,
///     #[rustango(max_length = 2)]
///     pub country: rustango::sql::ForeignKey<Country, String>,
/// }
/// # fn main() {}
/// ```
/// ```compile_fail,E0277
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_country")]
/// # pub struct Country {
/// #     #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>,
/// #     #[rustango(max_length = 2, unique)] pub code: String,
/// # }
/// #[derive(Clone, rustango::Model)]
/// #[rustango(table = "doc_city")]
/// pub struct City {
///     #[rustango(primary_key)]
///     pub id: rustango::sql::Auto<i64>,
///     pub country_code: rustango::sql::ForeignKey<Country, i64, rustango::col!(Country::code)>,
/// }
/// # fn main() {}
/// ```
/// ```compile_fail
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_country")]
/// # pub struct Country {
/// #     #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>,
/// #     #[rustango(max_length = 2, unique)] pub code: String,
/// # }
/// #[derive(Clone, rustango::Model)]
/// #[rustango(table = "doc_city")]
/// pub struct City {
///     #[rustango(primary_key)]
///     pub id: rustango::sql::Auto<i64>,
///     #[rustango(max_length = 2, on = "code")]
///     pub country_code: rustango::sql::ForeignKey<Country, String>,
/// }
/// # fn main() {}
/// ```
/// ```compile_fail,E0277
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_small")]
/// # pub struct Small { #[rustango(primary_key)] pub id: i32 }
/// #[derive(Clone, rustango::Model)]
/// #[rustango(table = "doc_holder")]
/// pub struct Holder {
///     #[rustango(primary_key)]
///     pub id: rustango::sql::Auto<i64>,
///     pub small: rustango::sql::ForeignKey<Small>,
/// }
/// # fn main() {}
/// ```
/// ```compile_fail,E0277
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_country")]
/// # pub struct Country {
/// #     #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>,
/// #     #[rustango(max_length = 2)] pub code: String,
/// # }
/// #[derive(Clone, rustango::Model)]
/// #[rustango(table = "doc_city")]
/// pub struct City {
///     #[rustango(primary_key)]
///     pub id: rustango::sql::Auto<i64>,
///     #[rustango(max_length = 2)]
///     pub country_code: rustango::sql::ForeignKey<Country, String, rustango::col!(Country::code)>,
/// }
/// # fn main() {}
/// ```
pub struct ForeignKey<T, K = i64, On = Pk> {
    key: K,
    cached: Option<Box<T>>,
    _on: PhantomData<fn() -> On>,
}

impl<T, K, On> ForeignKey<T, K, On> {
    /// A reference to the row whose target column holds `key`, not loaded.
    /// Same as `key.into()`.
    #[must_use]
    pub fn new(key: K) -> Self {
        Self {
            key,
            cached: None,
            _on: PhantomData,
        }
    }

    /// The key the FK column holds, loaded or not.
    #[must_use]
    pub fn key(&self) -> &K {
        &self.key
    }

    /// Consume and return the key.
    #[must_use]
    pub fn into_key(self) -> K {
        self.key
    }

    /// `true` once `.get()` or `select_related` has cached the parent.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.cached.is_some()
    }

    /// Borrow the cached parent if loaded.
    #[must_use]
    pub fn value(&self) -> Option<&T> {
        self.cached.as_deref()
    }

    /// Consume and yield the cached parent if loaded.
    #[must_use]
    pub fn into_value(self) -> Option<T> {
        self.cached.map(|v| *v)
    }

    /// Cache a parent decoded from the row that holds this key. Derive only:
    /// the join matched it, so the key is not compared again (MySQL's
    /// collation can match keys that differ in case).
    #[doc(hidden)]
    pub fn __set_loaded(&mut self, value: T) {
        self.cached = Some(Box::new(value));
    }

    /// Mutable access to the cached parent, for nested `select_related`.
    #[doc(hidden)]
    pub fn __value_mut(&mut self) -> Option<&mut T> {
        self.cached.as_deref_mut()
    }
}

impl<T: Model, K, On: FkTarget<T, K>> ForeignKey<T, K, On> {
    /// A loaded reference to `value`, keyed by its target column.
    ///
    /// # Errors
    /// [`super::UnsavedRow`] when that column has no value: an unsaved
    /// `Auto` key, or a NULL unique column.
    pub fn from_parent(value: T) -> Result<Self, UnsavedRow> {
        let table = T::SCHEMA.table;
        let key = On::key_of(&value).ok_or_else(|| {
            if T::SCHEMA.pk_column() == Some(On::COLUMN) {
                UnsavedRow::primary_key(table)
            } else {
                UnsavedRow {
                    table,
                    column: On::COLUMN,
                }
            }
        })?;
        Ok(Self {
            key,
            cached: Some(Box::new(value)),
            _on: PhantomData,
        })
    }
}

/// `FkTarget` of a FK field type, for `#[derive(Model)]`'s schema and the
/// compile-time check that `K` fits the target column.
#[doc(hidden)]
pub trait __FkField {
    const COLUMN: &'static str;
}

impl<T, K, On: FkTarget<T, K>> __FkField for ForeignKey<T, K, On> {
    const COLUMN: &'static str = On::COLUMN;
}

impl<F: __FkField> __FkField for Option<F> {
    const COLUMN: &'static str = F::COLUMN;
}

impl<T, K: Clone, On> crate::core::__FieldKey for ForeignKey<T, K, On> {
    type Key = K;
    fn __key(&self) -> Option<K> {
        Some(self.key.clone())
    }
}

impl<T: fmt::Debug, K: fmt::Debug, On> fmt::Debug for ForeignKey<T, K, On> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForeignKey")
            .field("key", &self.key)
            .field("value", &self.cached)
            .finish()
    }
}

impl<T: Clone, K: Clone, On> Clone for ForeignKey<T, K, On> {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            cached: self.cached.clone(),
            _on: PhantomData,
        }
    }
}

/// By key only: a loaded and an unloaded reference to one row are equal.
impl<T, K: PartialEq, On> PartialEq for ForeignKey<T, K, On> {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl<T, K: Eq, On> Eq for ForeignKey<T, K, On> {}

impl<T, K: Hash, On> Hash for ForeignKey<T, K, On> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key.hash(state);
    }
}

/// Serialize as the key regardless of load state, so audit JSON records
/// the parent's key without the target deriving `Serialize`.
impl<T, K: serde::Serialize, On> serde::Serialize for ForeignKey<T, K, On> {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        self.key.serialize(ser)
    }
}

/// Reads the key, unloaded: a FK column round-trips through JSON as its
/// key, which is what a REST client sends.
impl<'de, T, K: serde::Deserialize<'de>, On> serde::Deserialize<'de> for ForeignKey<T, K, On> {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        K::deserialize(de).map(Self::new)
    }
}

/// A placeholder (key `K::default()`), not a valid reference.
///
/// `#[derive(Serializer)]` needs `Default` on every field type and
/// overwrites it before use. Writing a row that still holds it inserts
/// key 0 and fails the FK constraint loudly.
impl<T, K: Default, On> Default for ForeignKey<T, K, On> {
    fn default() -> Self {
        Self::new(K::default())
    }
}

impl<T, K, On> From<K> for ForeignKey<T, K, On> {
    fn from(key: K) -> Self {
        Self::new(key)
    }
}

/// Always the key: writes of the child's row need only the FK column.
impl<T, K: Into<SqlValue>, On> From<ForeignKey<T, K, On>> for SqlValue {
    fn from(fk: ForeignKey<T, K, On>) -> Self {
        fk.key.into()
    }
}

/// Decodes the key column, unloaded; `.get()` loads the parent later.
#[cfg(feature = "postgres")]
impl<'r, T, K, On> sqlx::Decode<'r, sqlx::Postgres> for ForeignKey<T, K, On>
where
    K: sqlx::Decode<'r, sqlx::Postgres>,
{
    fn decode(
        value: <sqlx::Postgres as sqlx::Database>::ValueRef<'r>,
    ) -> Result<Self, sqlx::error::BoxDynError> {
        Ok(Self::new(<K as sqlx::Decode<sqlx::Postgres>>::decode(
            value,
        )?))
    }
}

/// `ForeignKey<T, K>` claims `K`'s Postgres type. The DDL writer
/// emits whatever column type the FK field's declared type maps to,
/// so this matches by construction.
#[cfg(feature = "postgres")]
impl<T, K, On> sqlx::Type<sqlx::Postgres> for ForeignKey<T, K, On>
where
    K: sqlx::Type<sqlx::Postgres>,
{
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        <K as sqlx::Type<sqlx::Postgres>>::type_info()
    }

    fn compatible(ty: &sqlx::postgres::PgTypeInfo) -> bool {
        <K as sqlx::Type<sqlx::Postgres>>::compatible(ty)
    }
}

/// MySQL Decode mirror for the bi-dialect path. Goes through
/// `FlatScalar`, which owns the MySQL cell rules (a `Uuid` key is
/// `CHAR(36)` text there).
#[cfg(feature = "mysql")]
impl<'r, T, K: FlatScalar, On> sqlx::Decode<'r, sqlx::MySql> for ForeignKey<T, K, On> {
    fn decode(
        value: <sqlx::MySql as sqlx::Database>::ValueRef<'r>,
    ) -> Result<Self, sqlx::error::BoxDynError> {
        Ok(Self::new(K::from_cell(<K::Cell as sqlx::Decode<
            sqlx::MySql,
        >>::decode(value)?)))
    }
}

#[cfg(feature = "mysql")]
impl<T, K: FlatScalar, On> sqlx::Type<sqlx::MySql> for ForeignKey<T, K, On> {
    fn type_info() -> sqlx::mysql::MySqlTypeInfo {
        <K::Cell as sqlx::Type<sqlx::MySql>>::type_info()
    }

    fn compatible(ty: &sqlx::mysql::MySqlTypeInfo) -> bool {
        <K::Cell as sqlx::Type<sqlx::MySql>>::compatible(ty)
    }
}

/// SQLite Decode mirror for the bi-dialect path. Mirrors the
/// Postgres + MySQL impls so `#[derive(Model)]` types with
/// `ForeignKey<T>` fields satisfy `FromRow<SqliteRow>`.
#[cfg(feature = "sqlite")]
impl<'r, T, K, On> sqlx::Decode<'r, sqlx::Sqlite> for ForeignKey<T, K, On>
where
    K: sqlx::Decode<'r, sqlx::Sqlite>,
{
    fn decode(
        value: <sqlx::Sqlite as sqlx::Database>::ValueRef<'r>,
    ) -> Result<Self, sqlx::error::BoxDynError> {
        Ok(Self::new(<K as sqlx::Decode<sqlx::Sqlite>>::decode(value)?))
    }
}

#[cfg(feature = "sqlite")]
impl<T, K, On> sqlx::Type<sqlx::Sqlite> for ForeignKey<T, K, On>
where
    K: sqlx::Type<sqlx::Sqlite>,
{
    fn type_info() -> sqlx::sqlite::SqliteTypeInfo {
        <K as sqlx::Type<sqlx::Sqlite>>::type_info()
    }

    fn compatible(ty: &sqlx::sqlite::SqliteTypeInfo) -> bool {
        <K as sqlx::Type<sqlx::Sqlite>>::compatible(ty)
    }
}

impl<T, K, On> ForeignKey<T, K, On>
where
    T: Model + crate::sql::DecodeModel,
    K: Clone + Into<SqlValue> + Send + Sync + 'static,
    On: FkTarget<T, K>,
{
    /// Load the parent on `pool` and cache it on the field.
    ///
    /// # Errors
    /// As [`Self::get_on`].
    pub async fn get(&mut self, pool: &crate::sql::Pool) -> Result<&T, ExecError> {
        self.get_on(pool).await
    }

    /// Load the parent on a [`crate::sql::SqlExecutor`] (e.g. a tenant
    /// connection whose `search_path` is set) and cache it on the field.
    /// A loaded FK returns the cache without SQL.
    ///
    /// # Errors
    /// [`ExecError::ForeignKeyTargetMissing`] when no target row holds the
    /// key, or the fetch's own errors.
    pub async fn get_on<'c, E: crate::sql::SqlExecutor<'c>>(
        &mut self,
        executor: E,
    ) -> Result<&T, ExecError> {
        let value = match self.cached.take() {
            Some(value) => value,
            None => {
                let key: SqlValue = self.key.clone().into();
                // A key lookup, as `select_related`: a trashed parent still loads.
                let mut rows: Vec<T> = QuerySet::<T>::new()
                    .with_trashed()
                    .filter_op(On::FIELD, Op::Eq, key.clone())
                    .fetch_on(executor)
                    .await?;
                let value = rows
                    .pop()
                    .ok_or_else(|| ExecError::ForeignKeyTargetMissing {
                        table: T::SCHEMA.table,
                        pk: key.to_display_string(),
                    })?;
                Box::new(value)
            }
        };
        Ok(&**self.cached.insert(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn new_holds_the_key_unloaded() {
        let fk: ForeignKey<()> = ForeignKey::new(42);
        assert_eq!(*fk.key(), 42);
        assert!(!fk.is_loaded());
        assert!(fk.value().is_none());
        assert_eq!(fk.into_key(), 42);
    }

    #[test]
    fn set_loaded_caches_value_and_keeps_key() {
        let mut fk: ForeignKey<String> = ForeignKey::new(7);
        fk.__set_loaded("alice".to_string());
        assert_eq!(*fk.key(), 7);
        assert!(fk.is_loaded());
        assert_eq!(fk.value(), Some(&"alice".to_string()));
        assert_eq!(fk.into_value(), Some("alice".to_string()));
    }

    #[test]
    fn from_k_yields_unloaded() {
        let fk: ForeignKey<()> = 99_i64.into();
        assert_eq!(*fk.key(), 99);
        assert!(!fk.is_loaded());
    }

    #[test]
    fn into_sqlvalue_gives_the_key_in_either_state() {
        let unloaded: ForeignKey<()> = ForeignKey::new(1_i64);
        let mut loaded: ForeignKey<()> = ForeignKey::new(2_i64);
        loaded.__set_loaded(());
        assert!(matches!(SqlValue::from(unloaded), SqlValue::I64(1)));
        assert!(matches!(SqlValue::from(loaded), SqlValue::I64(2)));
    }

    #[test]
    fn into_value_is_none_when_unloaded() {
        let unloaded: ForeignKey<u32> = ForeignKey::new(4_i64);
        assert_eq!(unloaded.into_value(), None);
    }

    /// Load state never changes equality or hash: both compare the key.
    #[test]
    fn eq_and_hash_compare_the_key_only() {
        let a: ForeignKey<String> = ForeignKey::new(5);
        let mut b: ForeignKey<String> = ForeignKey::new(5);
        b.__set_loaded("bob".into());
        let c: ForeignKey<String> = ForeignKey::new(6);
        assert_eq!(a, b);
        assert_ne!(a, c);
        let set: HashSet<_> = [a, b, c].into_iter().collect();
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn serde_round_trips_the_key_unloaded() {
        let mut fk: ForeignKey<String> = ForeignKey::new(3);
        fk.__set_loaded("x".into());
        assert_eq!(serde_json::to_string(&fk).unwrap(), "3");
        let back: ForeignKey<String> = serde_json::from_str("3").unwrap();
        assert_eq!(back, fk);
        assert!(!back.is_loaded());
    }

    // ----- Non-i64 key shapes -----

    #[test]
    fn string_key_lowers_to_sqlvalue_string() {
        let fk: ForeignKey<(), String> = ForeignKey::new("k".to_owned());
        assert_eq!(fk.key(), "k");
        match SqlValue::from(fk) {
            SqlValue::String(s) => assert_eq!(s, "k"),
            other => panic!("expected SqlValue::String, got {other:?}"),
        }
    }

    #[test]
    fn uuid_key_round_trip() {
        let id = uuid::Uuid::nil();
        let fk: ForeignKey<(), uuid::Uuid> = ForeignKey::new(id);
        assert_eq!(*fk.key(), id);
        match SqlValue::from(fk) {
            SqlValue::Uuid(u) => assert_eq!(u, id),
            other => panic!("expected SqlValue::Uuid, got {other:?}"),
        }
    }
}
