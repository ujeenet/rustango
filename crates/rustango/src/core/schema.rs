//! Schema types: what every model in the registry looks like at runtime.

// A new public struct here must be `#[non_exhaustive]` with a `const fn`
// constructor, so it can grow without a breaking release.
#![deny(clippy::exhaustive_structs)]

#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
use super::OrderItem;
use super::{FieldType, QueryError, SqlValue};
use crate::core::{Expr, Filter, Op, WhereExpr};
use crate::orm::audit::{
    AuditedCascade, AuditedCreate, AuditedDelete, AuditedRow, AuditedUpdate, AuditedUpdateRecord,
};
use crate::secret_keys;
use chrono::Utc;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Static description of a single column on a model.
///
/// The derive macro fills this in; the query layer and the migration
/// writer read it.
///
/// `max_length`, `min` and `max` come from
/// `#[rustango(max_length = …, min = …, max = …)]`. The query layer
/// checks writes against them, and the migration writer turns them
/// into `VARCHAR(N)` and `CHECK` constraints.
///
/// `default` is the raw SQL placed after `DEFAULT` in DDL, such as
/// `"0"`, `"'draft'"` or `"NOW()"`. Set it with
/// `#[rustango(default = "…")]`. The string goes in as written, so
/// you must make it valid SQL and quote any string literal yourself.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct FieldSchema {
    pub name: &'static str,
    pub column: &'static str,
    pub ty: FieldType,
    pub nullable: bool,
    pub primary_key: bool,
    pub relation: Option<Relation>,
    /// Maximum string length in characters. Only meaningful for `FieldType::String`.
    ///
    /// A key needs one: MySQL cannot index the LONGTEXT an unbounded
    /// `String` becomes.
    ///
    /// ```compile_fail
    /// #[derive(rustango::Model)]
    /// #[rustango(table = "doc_keyed")]
    /// pub struct Keyed {
    ///     #[rustango(primary_key)]
    ///     pub id: i64,
    ///     #[rustango(unique)]
    ///     pub email: String,
    /// }
    /// # fn main() {}
    /// ```
    ///
    /// ```
    /// #[derive(rustango::Model)]
    /// #[rustango(table = "doc_keyed")]
    /// pub struct Keyed {
    ///     #[rustango(primary_key)]
    ///     pub id: i64,
    ///     #[rustango(unique, max_length = 254)]
    ///     pub email: String,
    /// }
    /// # fn main() {}
    /// ```
    pub max_length: Option<u32>,
    /// Inclusive integer lower bound. Only meaningful for `I32`/`I64`.
    pub min: Option<i64>,
    /// Inclusive integer upper bound. Only meaningful for `I32`/`I64`.
    pub max: Option<i64>,
    /// Raw SQL expression for the column's `DEFAULT` clause, if any.
    pub default: Option<&'static str>,
    /// `true` when the Rust type is `Auto<T>`: a server-assigned value
    /// that becomes `BIGSERIAL` / `SERIAL`. An `Auto::Unset` column is
    /// left out of the INSERT so the database default fires. The
    /// migration writer reads this flag; the macro's INSERT path does
    /// the omission.
    pub auto: bool,
    /// `#[rustango(auto_now)]`: restamped on every update by the admin,
    /// ViewSet, `ModelForm` and `UpdateView`, unlike `auto_now_add`.
    pub auto_now: bool,
    /// `true` when `#[rustango(unique)]` is present. The DDL writer emits
    /// `UNIQUE` inline on the column definition.
    pub unique: bool,
    /// Raw SQL for a `GENERATED ALWAYS AS (...) STORED` column. When
    /// `Some`, the DDL writer emits the generated-column clause and
    /// the macro leaves the column out of every INSERT and UPDATE,
    /// because the database always computes it. Reading it back with
    /// `FromRow` works like any other column.
    ///
    /// For example `#[rustango(generated_as = "price * quantity")]`
    /// on `total: f64` gives
    /// `total DOUBLE PRECISION GENERATED ALWAYS AS (price * quantity) STORED`.
    pub generated_as: Option<&'static str>,
    /// Short caption shown under the admin form input, from
    /// `#[rustango(help_text = "...")]`. `None` means no caption.
    pub help_text: Option<&'static str>,
    /// `choices`: the allowed values for a string field.
    /// Set it with
    /// `#[rustango(choices = "draft:Draft, published:Published")]`.
    /// Each comma-separated pair is `value:label`; without a `:` the
    /// value is also the label. When `Some`, the admin renders a
    /// `<select>` and `validate_value` rejects anything not listed.
    /// Only meaningful for `FieldType::String`.
    pub choices: Option<&'static [(&'static str, &'static str)]>,
    /// `db_comment`: a database-side column comment from
    /// `#[rustango(db_comment = "...")]`. MySQL puts it inline on the
    /// column. Postgres emits a separate `COMMENT ON COLUMN` after
    /// the table. SQLite has no column comments and drops it.
    pub db_comment: Option<&'static str>,
    /// `verbose_name`: a readable label for admin
    /// headers and form labels, from
    /// `#[rustango(verbose_name = "Display title")]`. When `None`,
    /// fall back to [`Self::name`].
    pub verbose_name: Option<&'static str>,
    /// `editable`. `true`, the default, shows the field
    /// in admin and form renderers. `false` drops it from the admin
    /// change form completely, though detail and list views still
    /// show the value; no generic form, admin or ViewSet write sets it.
    /// Set it with `#[rustango(editable = false)]`.
    ///
    /// This differs from the model-level `admin.readonly_fields`,
    /// which renders the input but disables it.
    pub editable: bool,
    /// `blank`. `true` lets the form layer accept an
    /// empty value even when the column is `NOT NULL`: the admin form
    /// drops the `required` attribute and form validators treat `""`
    /// as valid. Set it with `#[rustango(blank)]`.
    ///
    /// This is not `nullable`, which decides whether the column
    /// accepts NULL. A field can be `nullable = false, blank = true`
    /// to demand a value in the database but accept `""` from a form.
    pub blank: bool,
    /// Case-insensitive text. When `true`, the DDL writer emits
    /// a case-insensitive column type: `CITEXT` on Postgres, where a
    /// migration first runs `CREATE EXTENSION IF NOT EXISTS citext SCHEMA public;`,
    /// `TEXT COLLATE NOCASE` on SQLite, and a
    /// `utf8mb4_0900_as_ci` (MariaDB: `utf8mb4_uca1400_nopad_as_ci`) column on MySQL. So
    /// `WHERE col = 'foo'` also matches `'FOO'` with no `LOWER(…)`
    /// in the query.
    ///
    /// Set it with `#[rustango(citext)]`. Only meaningful for
    /// `FieldType::String`.
    pub case_insensitive: bool,
    /// What happens to this row when the referenced row is deleted.
    /// `None` leaves the clause off, so the database default applies,
    /// which is `NO ACTION` on every supported backend. `Some(action)`
    /// makes the migration writer append
    /// `ON DELETE <action.as_sql()>` to the FK constraint.
    ///
    /// Only meaningful when [`Self::relation`] is `Some(Relation::Fk
    /// {..})` or `Some(Relation::O2O {..})`; ignored on plain columns.
    /// Set it with `#[rustango(on_delete = "cascade" | "restrict" |
    /// "set_null" | "set_default" | "no_action")]`, case-insensitive.
    pub fk_on_delete: Option<OnDeleteAction>,
    /// `validators`: names of value checks to run on
    /// every INSERT and UPDATE through the typed query layer. Set
    /// them with `#[rustango(validators = "email,url")]`.
    ///
    /// Each name maps to a function in the `validators` module, such
    /// as [`crate::core::validators::validate_email`], `validate_url`,
    /// `validate_slug`, `validate_uuid`, `validate_ipv4` or
    /// `validate_filepath`. The derive refuses an unknown name, and
    /// `validators` on a non-`String` field, at compile time; a
    /// hand-built schema with an unknown name gets
    /// [`crate::core::QueryError::UnknownValidator`] at write time.
    ///
    /// ```
    /// #[derive(rustango::Model)]
    /// #[rustango(table = "doc_contact")]
    /// pub struct Contact {
    ///     #[rustango(primary_key)]
    ///     pub id: i64,
    ///     #[rustango(max_length = 254, validators = "email")]
    ///     pub email: Option<String>,
    /// }
    /// # fn main() {}
    /// ```
    ///
    /// ```compile_fail
    /// #[derive(rustango::Model)]
    /// #[rustango(table = "doc_contact")]
    /// pub struct Contact {
    ///     #[rustango(primary_key)]
    ///     pub id: i64,
    ///     #[rustango(max_length = 254, validators = "emial")]
    ///     pub email: String,
    /// }
    /// # fn main() {}
    /// ```
    ///
    /// ```compile_fail
    /// #[derive(rustango::Model)]
    /// #[rustango(table = "doc_contact")]
    /// pub struct Contact {
    ///     #[rustango(primary_key)]
    ///     pub id: i64,
    ///     #[rustango(validators = "integer")]
    ///     pub age: i32,
    /// }
    /// # fn main() {}
    /// ```
    pub validators: &'static [&'static str],
    /// The cast of a `Cast<C>` field; `None` for any other field.
    pub cast: Option<FieldCast>,
    /// `#[rustango(secret)]` is `Some(true)`, `secret = false` is `Some(false)`
    /// (overrides the name rules); `None` leaves it to [`Self::is_credential`]'s names.
    pub secret: Option<bool>,
    /// `#[rustango(max_digits = P, decimal_places = S)]` on a `Decimal`
    /// field; `None` keeps an unsized `NUMERIC` read at the value's own scale.
    pub decimal: Option<DecimalSpec>,
}

/// The `NUMERIC(P, S)` shape of a `Decimal` column: writes with more than
/// `S` fraction or `P - S` whole digits are refused, reads come back at scale `S`.
///
/// ```
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_price")]
/// pub struct Price {
///     #[rustango(primary_key)]
///     pub id: i64,
///     #[rustango(max_digits = 10, decimal_places = 2)]
///     pub amount: rust_decimal::Decimal,
/// }
/// # fn main() {}
/// ```
///
/// Both attributes are needed:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_price")]
/// pub struct Price {
///     #[rustango(primary_key)]
///     pub id: i64,
///     #[rustango(max_digits = 10)]
///     pub amount: rust_decimal::Decimal,
/// }
/// # fn main() {}
/// ```
///
/// `decimal_places` cannot exceed `max_digits`:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_price")]
/// pub struct Price {
///     #[rustango(primary_key)]
///     pub id: i64,
///     #[rustango(max_digits = 2, decimal_places = 3)]
///     pub amount: rust_decimal::Decimal,
/// }
/// # fn main() {}
/// ```
///
/// Only a `Decimal` field takes them:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_price")]
/// pub struct Price {
///     #[rustango(primary_key)]
///     pub id: i64,
///     #[rustango(max_digits = 10, decimal_places = 2)]
///     pub amount: f64,
/// }
/// # fn main() {}
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DecimalSpec {
    max_digits: u32,
    decimal_places: u32,
}

impl DecimalSpec {
    /// `rust_decimal` holds every 28-digit value, so no column is wider.
    pub const MAX_DIGITS: u32 = 28;

    /// `NUMERIC(max_digits, decimal_places)`.
    ///
    /// # Panics
    /// When `max_digits` is not in `1..=28` or `decimal_places > max_digits`;
    /// in a `const` that is a compile error.
    #[must_use]
    pub const fn new(max_digits: u32, decimal_places: u32) -> Self {
        assert!(
            max_digits >= 1 && max_digits <= Self::MAX_DIGITS,
            "max_digits must be 1..=28"
        );
        assert!(
            decimal_places <= max_digits,
            "decimal_places cannot exceed max_digits"
        );
        Self {
            max_digits,
            decimal_places,
        }
    }

    /// `P`: total digits.
    #[must_use]
    pub const fn max_digits(self) -> u32 {
        self.max_digits
    }

    /// `S`: digits after the point.
    #[must_use]
    pub const fn decimal_places(self) -> u32 {
        self.decimal_places
    }

    /// `d` at scale `S`, as PG and MySQL send a `NUMERIC(P, S)` cell; the
    /// one read rescale, so every backend prints the same text.
    #[must_use]
    pub fn rescale(self, mut d: rust_decimal::Decimal) -> rust_decimal::Decimal {
        d.rescale(self.decimal_places);
        d
    }
}

/// How a `Cast<C>` field stores its value.
///
/// The derive reads it from the field type as written, so it accepts only
/// `Cast<C>` or `Option<Cast<C>>`: an alias would hide the cast, and is refused.
///
/// ```compile_fail
/// use rustango::orm::casts::{Cast, EncryptedString};
/// type Secret = Cast<EncryptedString>;
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_secret")]
/// pub struct Doc {
///     #[rustango(primary_key)]
///     pub id: i64,
///     pub token: Secret,
/// }
/// # fn main() {}
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldCast {
    /// Sealed under `RUSTANGO_SECRET_KEY`, as `EncryptedString` does, so
    /// `reseal-tenant-secrets` re-seals it after a key rotation.
    Sealed,
    /// Any other cast.
    Other,
}

/// Each keyed `String` shape is refused without `max_length`:
/// primary key, field index, a container index on a renamed column, and
/// a foreign key. The first block is the twin that compiles.
/// ```
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_parent")]
/// # pub struct Parent { #[rustango(primary_key, max_length = 8)] pub code: String }
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_keys", index("mail"))]
/// pub struct Keys {
///     #[rustango(primary_key, max_length = 8)]
///     pub code: String,
///     #[rustango(index, max_length = 32)]
///     pub tag: String,
///     #[rustango(column = "mail", max_length = 254)]
///     pub email: String,
///     #[rustango(max_length = 8)]
///     pub parent: rustango::sql::ForeignKey<Parent, String>,
/// }
/// # fn main() {}
/// ```
/// ```compile_fail
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_parent")]
/// # pub struct Parent { #[rustango(primary_key, max_length = 8)] pub code: String }
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_keys", index("mail"))]
/// pub struct Keys {
///     #[rustango(primary_key)]
///     pub code: String,
///     #[rustango(index, max_length = 32)]
///     pub tag: String,
///     #[rustango(column = "mail", max_length = 254)]
///     pub email: String,
///     #[rustango(max_length = 8)]
///     pub parent: rustango::sql::ForeignKey<Parent, String>,
/// }
/// # fn main() {}
/// ```
/// ```compile_fail
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_parent")]
/// # pub struct Parent { #[rustango(primary_key, max_length = 8)] pub code: String }
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_keys", index("mail"))]
/// pub struct Keys {
///     #[rustango(primary_key, max_length = 8)]
///     pub code: String,
///     #[rustango(index)]
///     pub tag: String,
///     #[rustango(column = "mail", max_length = 254)]
///     pub email: String,
///     #[rustango(max_length = 8)]
///     pub parent: rustango::sql::ForeignKey<Parent, String>,
/// }
/// # fn main() {}
/// ```
/// ```compile_fail
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_parent")]
/// # pub struct Parent { #[rustango(primary_key, max_length = 8)] pub code: String }
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_keys", index("mail"))]
/// pub struct Keys {
///     #[rustango(primary_key, max_length = 8)]
///     pub code: String,
///     #[rustango(index, max_length = 32)]
///     pub tag: String,
///     #[rustango(column = "mail")]
///     pub email: String,
///     #[rustango(max_length = 8)]
///     pub parent: rustango::sql::ForeignKey<Parent, String>,
/// }
/// # fn main() {}
/// ```
/// ```compile_fail
/// # #[derive(Clone, rustango::Model)] #[rustango(table = "doc_parent")]
/// # pub struct Parent { #[rustango(primary_key, max_length = 8)] pub code: String }
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_keys", index("mail"))]
/// pub struct Keys {
///     #[rustango(primary_key, max_length = 8)]
///     pub code: String,
///     #[rustango(index, max_length = 32)]
///     pub tag: String,
///     #[rustango(column = "mail", max_length = 254)]
///     pub email: String,
///     pub parent: rustango::sql::ForeignKey<Parent, String>,
/// }
/// # fn main() {}
/// ```
#[cfg(doctest)]
pub struct KeyedStringsNeedMaxLength;

impl FieldSchema {
    /// A plain `NOT NULL` column; every other field is off or empty,
    /// except `editable`. Set the rest by assigning fields:
    ///
    /// ```
    /// use rustango::core::{FieldSchema, FieldType};
    ///
    /// const ID: FieldSchema = {
    ///     let mut f = FieldSchema::new("id", "id", FieldType::I64);
    ///     f.primary_key = true;
    ///     f
    /// };
    /// ```
    #[must_use]
    pub const fn new(name: &'static str, column: &'static str, ty: FieldType) -> Self {
        Self {
            name,
            column,
            ty,
            nullable: false,
            primary_key: false,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: false,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }
    }

    /// Readable label for this field: `verbose_name` if set, else the
    /// Rust field name. Renderers should call this instead of
    /// repeating the fallback.
    #[must_use]
    pub fn display_label(&self) -> &'static str {
        self.verbose_name.unwrap_or(self.name)
    }

    /// `true` for a credential: a sealed cast, `#[rustango(secret)]`, or, unless
    /// `secret = false`, a credential name on the field or its column.
    #[must_use]
    pub fn is_credential(&self) -> bool {
        matches!(self.cast, Some(FieldCast::Sealed))
            || self.secret.unwrap_or_else(|| {
                secret_keys::is_credential_column_name(self.name)
                    || secret_keys::is_credential_column_name(self.column)
            })
    }

    /// The model a foreign key points at, and the column whose value it stores.
    /// `None` for any other field, and for a target that is not registered.
    pub(crate) fn fk_target(&self) -> Option<(&'static ModelSchema, &'static FieldSchema)> {
        let (Relation::Fk { to, on } | Relation::O2O { to, on }) = self.relation?;
        let target = ModelEntry::for_table(to)?.schema;
        Some((target, target.field_by_column(on)?))
    }

    /// `true` when the stored value is a credential: this field's own, or the
    /// credential of another table that a foreign key repeats.
    pub(crate) fn stores_credential(&self) -> bool {
        self.is_credential() || self.fk_target().is_some_and(|(_, key)| key.is_credential())
    }

    /// `true` for a server-assigned timestamp: an
    /// `#[rustango(auto_now_add)]` or `#[rustango(auto_now)]` column.
    ///
    /// **A writer that builds an INSERT from the schema, rather than
    /// from the macro's codegen, must fill these from the clock.** No
    /// client payload carries them, so such a writer would otherwise
    /// omit the column and let the database default fire. On a SQLite
    /// database created by an older version that default is
    /// `CURRENT_TIMESTAMP`, whose `YYYY-MM-DD HH:MM:SS` text sorts
    /// below the canonical spelling. Cursor pagination keyed on the
    /// column then serves page one forever, and `ALTER TABLE` on
    /// SQLite cannot replace the default.
    ///
    /// This is inferred, not stored, and the inference is exact: the
    /// macro rejects a non-PK `Auto<T>` field unless it has
    /// `auto_uuid`, `default_uuid_v7`, `auto_now_add` or `auto_now`,
    /// and only the last two may be `DateTime`.
    #[must_use]
    pub const fn is_auto_timestamp(&self) -> bool {
        self.auto && !self.primary_key && matches!(self.ty, FieldType::DateTime)
    }

    /// An integer `Auto<T>`: a sequence / AUTO_INCREMENT column, the only
    /// PK MySQL's `LAST_INSERT_ID()` can report.
    #[must_use]
    pub const fn is_serial(&self) -> bool {
        self.auto && matches!(self.ty, FieldType::I16 | FieldType::I32 | FieldType::I64)
    }

    /// The value a schema-driven INSERT supplies for a server-assigned
    /// column: the clock for `auto_now*`, a fresh v7 for `default_uuid_v7`.
    pub(crate) fn insert_stamp(&self, now: chrono::DateTime<Utc>) -> Option<SqlValue> {
        if self.is_auto_timestamp() {
            Some(SqlValue::DateTime(now))
        } else if self.is_rust_side_uuid() {
            Some(SqlValue::Uuid(uuid::Uuid::now_v7()))
        } else {
            None
        }
    }

    /// An `Auto<Uuid>` the writer must fill Rust-side (`default_uuid_v7`).
    /// Inferred: `auto_uuid` always carries a `gen_random_uuid()` default.
    #[must_use]
    pub const fn is_rust_side_uuid(&self) -> bool {
        self.auto && matches!(self.ty, FieldType::Uuid) && self.default.is_none()
    }

    /// Whether a form or request body may set this column in `kind`.
    /// A natural PK is input on insert, never on update; an
    /// `editable = false` field never is.
    #[must_use]
    pub fn accepts_input(&self, kind: WriteKind) -> bool {
        self.editable
            && !self.auto
            && self.generated_as.is_none()
            && !(self.primary_key && kind == WriteKind::Update)
    }
}

/// Which statement a schema-driven writer is building.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteKind {
    Insert,
    Update,
}

/// Static description of a relation to another model.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Relation {
    /// Foreign key. The local column references `to.<on>`.
    #[non_exhaustive]
    Fk { to: &'static str, on: &'static str },
    /// One-to-one. Same shape as FK, separate variant for callers that care.
    #[non_exhaustive]
    O2O { to: &'static str, on: &'static str },
}

impl Relation {
    /// A foreign key to `to.<on>`. The variant cannot be built by hand
    /// outside the crate:
    ///
    /// ```compile_fail
    /// let _ = rustango::core::Relation::Fk { to: "user", on: "id" };
    /// ```
    #[must_use]
    pub const fn fk(to: &'static str, on: &'static str) -> Self {
        Self::Fk { to, on }
    }

    /// A one-to-one link to `to.<on>`.
    #[must_use]
    pub const fn o2o(to: &'static str, on: &'static str) -> Self {
        Self::O2O { to, on }
    }
}

/// The `ON DELETE` clause
/// on `ALTER TABLE … ADD FOREIGN KEY`. When
/// [`FieldSchema::fk_on_delete`] is `None`, the migration writer
/// leaves the clause off and the database default applies, which is
/// `NO ACTION` on every supported backend.
///
/// Set it with `#[rustango(on_delete = "cascade" | "restrict" |
/// "set_null" | "set_default" | "no_action")]`, case-insensitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnDeleteAction {
    /// `ON DELETE CASCADE` — delete this row when the referenced row goes.
    Cascade,
    /// `ON DELETE RESTRICT` — block the parent delete if any child references it.
    Restrict,
    /// `ON DELETE SET NULL` — null out the FK column. Requires a nullable column.
    SetNull,
    /// `ON DELETE SET DEFAULT` — reset the FK column to its declared `DEFAULT`.
    SetDefault,
    /// `ON DELETE NO ACTION` — an explicit no-op. Same as leaving the
    /// clause off on most backends, but clearer when a project always
    /// states the FK action.
    NoAction,
}

impl OnDeleteAction {
    /// SQL token rendered after `ON DELETE` in `ALTER TABLE … ADD
    /// CONSTRAINT`.
    ///
    /// The token is the same on PG, MySQL and SQLite, but the server
    /// behaviour is not. Two cases differ on MySQL 8.0:
    ///
    /// - `SetNull` on a NOT NULL column is `ERROR 1830` at DDL time on
    ///   MySQL. PG and SQLite accept the constraint and fail only at
    ///   delete time. [`UPGRADING.md`] has the fix.
    /// - `SetDefault` works on PG and SQLite, but InnoDB parses and
    ///   ignores it. MySQL still records `DELETE_RULE = 'SET DEFAULT'`
    ///   in `information_schema`, so introspection looks right while
    ///   the parent delete is refused with error 1451. So the migration
    ///   writer refuses it on MySQL.
    ///
    /// [`UPGRADING.md`]: https://github.com/ujeenet/rustango/blob/main/UPGRADING.md
    #[must_use]
    pub const fn as_sql(self) -> &'static str {
        match self {
            Self::Cascade => "CASCADE",
            Self::Restrict => "RESTRICT",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
            Self::NoAction => "NO ACTION",
        }
    }
}

/// A generic ("any model") foreign key, declared at the model level.
/// It pairs a `content_type_id` column with an `object_pk` column.
/// Together they point at a row in any registered model, and the
/// model can differ per row.
///
/// Use it for audit-log targets, comments on anything,
/// activity-stream entries and generic tags. See
/// [`crate::orm::contenttypes::GenericForeignKey`] for the runtime value
/// type and `prefetch_generic` for batched loading.
///
/// Declare it with
/// `#[rustango(generic_fk(name = "target", ct_column = "content_type_id",
/// pk_column = "object_pk"))]`. The admin renders such columns as
/// links to the target.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct GenericRelation {
    /// Name for the relation, used in admin labels and error
    /// messages.
    pub name: &'static str,
    /// Column on this table holding the `content_type_id` FK to
    /// `rustango_content_types.id`.
    pub ct_column: &'static str,
    /// Column on this table holding the target row's primary key.
    pub pk_column: &'static str,
}

impl GenericRelation {
    /// A generic FK: the content-type column, then the object-PK column.
    #[must_use]
    pub const fn new(name: &'static str, ct_column: &'static str, pk_column: &'static str) -> Self {
        Self {
            name,
            ct_column,
            pk_column,
        }
    }
}

/// Reverse-FK existence metadata from
/// `#[rustango(reverse_has(name, child, child_fk_column))]`. It holds
/// the child table, child FK column and self PK column, which is what
/// a correlated `EXISTS (SELECT 1 FROM child WHERE child_fk_column =
/// <outer>.self_pk_column)` needs.
///
/// It lives in `ModelSchema`, not only in macro output, because
/// `QuerySet::where_has(name)` and `where_doesnt_have(name)` must
/// resolve a relation by name with no `self` value at hand.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ReverseRelation {
    /// Relation name as declared in `reverse_has(name = "books")`.
    /// Queryset shortcuts look it up by this.
    pub name: &'static str,
    /// `ModelSchema` of the **child** model, which is the `FROM` of
    /// the correlated subquery. The macro fills it from
    /// `<Child as Model>::SCHEMA`, so building a
    /// [`super::query::SelectQuery`] needs no runtime type lookup.
    pub child_schema: &'static ModelSchema,
    /// Column on the child table that references this model's primary
    /// key. For `Book::author_id: ForeignKey<Author>` that is
    /// `"author_id"`.
    pub child_fk_column: &'static str,
    /// Primary-key column on **this** model's table, the `OuterRef`
    /// target. Defaults to `"id"`.
    pub self_pk_column: &'static str,
}

impl ReverseRelation {
    /// A reverse FK: the child model, its FK column, then this model's PK column.
    #[must_use]
    pub const fn new(
        name: &'static str,
        child_schema: &'static ModelSchema,
        child_fk_column: &'static str,
        self_pk_column: &'static str,
    ) -> Self {
        Self {
            name,
            child_schema,
            child_fk_column,
            self_pk_column,
        }
    }

    /// The child's FK field; [`Self::child_fk_column`] may name its field or column.
    #[doc(hidden)]
    #[must_use]
    pub fn child_fk(&self) -> Option<&'static FieldSchema> {
        self.child_schema
            .field_by_name_or_column(self.child_fk_column)
    }

    /// The name of [`Self::child_fk`]; an unknown one stays as written, so
    /// the query built on it reports it.
    #[doc(hidden)]
    #[must_use]
    pub fn child_fk_name(&self) -> &'static str {
        self.child_fk().map_or(self.child_fk_column, |f| f.name)
    }

    /// `child.fk = <outer>.self_pk_column`, the correlation of every subquery
    /// over this relation.
    pub(crate) fn of_the_outer_row(&self) -> WhereExpr {
        WhereExpr::ExprCompare {
            lhs: Expr::Column(self.child_fk().map_or(self.child_fk_column, |f| f.column)),
            op: Op::Eq,
            rhs: Expr::OuterRef(self.self_pk_column),
        }
    }
}

/// Metadata for a **reverse generic-FK** relation, from
/// `#[rustango(generic_has(name, child, ct_column, pk_column))]`. It
/// lets a queryset answer "do polymorphic children point at me?" by
/// name, the way [`ReverseRelation`] does for a plain reverse FK.
///
/// The child is discriminated by content type: its `pk_column`, such
/// as `object_pk`, holds the parent's PK, and its `ct_column`, such as
/// `content_type_id`, holds the parent's content-type id. The
/// existence subquery ANDs in
/// `ct_column = (SELECT id FROM rustango_content_types WHERE "table" =
/// '<parent_table>')`, so only children pointing at *this* model
/// match. The parent table name is a compile-time constant, so no
/// async content-type lookup is needed.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct GenericReverseRelation {
    /// Relation name as declared in `generic_has(name = "tags")`.
    pub name: &'static str,
    /// `ModelSchema` of the **child** model, the `FROM` of the
    /// correlated subquery. The macro fills it from
    /// `<Child as Model>::SCHEMA`.
    pub child_schema: &'static ModelSchema,
    /// Column on the child table holding the parent's content-type id,
    /// such as `"content_type_id"`.
    pub ct_column: &'static str,
    /// Column on the child table holding the parent's primary key,
    /// such as `"object_pk"`. This is what the `OuterRef` matches.
    pub pk_column: &'static str,
    /// Primary-key column on **this** (parent) model's table. The
    /// derive defaults it to the model's PK column.
    pub self_pk_column: &'static str,
}

impl GenericReverseRelation {
    /// A reverse generic FK: the child, its content-type and object-PK
    /// columns, then this model's PK column.
    #[must_use]
    pub const fn new(
        name: &'static str,
        child_schema: &'static ModelSchema,
        ct_column: &'static str,
        pk_column: &'static str,
        self_pk_column: &'static str,
    ) -> Self {
        Self {
            name,
            child_schema,
            ct_column,
            pk_column,
            self_pk_column,
        }
    }
}

/// A multi-column ("composite") foreign key, declared at the model
/// level. Single-column FKs stay in [`FieldSchema::relation`];
/// composite ones live here so each column keeps its plain Rust type.
///
/// Declare it with
/// `#[rustango(fk_composite(name = "audit_target", to = "rustango_audit_log",
/// on = ("entity_table", "entity_pk"), from = ("table_name", "row_pk")))]`.
/// `from` and `on` must be the same length, or the macro errors.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct CompositeFkRelation {
    /// Name for the relation, used in admin labels, error messages
    /// and as the prefix for generated reverse accessors.
    pub name: &'static str,
    /// SQL table name of the target model.
    pub to: &'static str,
    /// Columns on this table that make up the FK, in declaration
    /// order. Same length as `on`.
    pub from: &'static [&'static str],
    /// Columns on the target table the FK points at, in the same
    /// order as `from`.
    pub on: &'static [&'static str],
}

impl CompositeFkRelation {
    /// A composite FK from the local `from` columns to `to.on`, matched by position.
    #[must_use]
    pub const fn new(
        name: &'static str,
        to: &'static str,
        from: &'static [&'static str],
        on: &'static [&'static str],
    ) -> Self {
        Self { name, to, from, on }
    }
}

/// One many-to-many relation, from
/// `#[rustango(m2m(name = "tags", to = "app_tags", through = "post_tags",
///                 src = "post_id", dst = "tag_id"))]`.
///
/// It lives in [`ModelSchema::m2m`] and matches **no** column on the
/// source table. The migration writer reads it to emit `CREATE TABLE`
/// for the junction table.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct M2MRelation {
    /// Rust accessor name used to generate the `<name>_m2m()` method.
    pub name: &'static str,
    /// SQL name of the target (destination) table.
    pub to: &'static str,
    /// SQL name of the junction (through) table.
    pub through: &'static str,
    /// Column in the junction table that references the source model's PK.
    pub src_col: &'static str,
    /// Column in the junction table that references the target model's PK.
    pub dst_col: &'static str,
    /// Whether the migration writer creates the junction table. The
    /// default `true` emits `CREATE TABLE <through> (src_col,
    /// dst_col, UNIQUE(src_col, dst_col))`.
    ///
    /// Set `#[rustango(m2m(..., auto_create = false))]` when you
    /// declare the through table yourself with `#[derive(Model)]` and
    /// extra columns on it.
    pub auto_create: bool,
}

impl M2MRelation {
    /// A relation whose junction table the migration writer creates
    /// (`auto_create = true`).
    #[must_use]
    pub const fn new(
        name: &'static str,
        to: &'static str,
        through: &'static str,
        src_col: &'static str,
        dst_col: &'static str,
    ) -> Self {
        Self {
            name,
            to,
            through,
            src_col,
            dst_col,
            auto_create: true,
        }
    }

    /// PK column of the registered model on `to`; `"id"` when none is registered.
    #[must_use]
    pub fn target_pk_column(&self) -> &'static str {
        ModelEntry::for_table(self.to)
            .and_then(|e| e.schema.pk_column())
            .unwrap_or("id")
    }
}

/// Byte equality in a const context.
#[doc(hidden)]
#[must_use]
pub const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn str_in(s: &str, list: &[&str]) -> bool {
    let mut i = 0;
    while i < list.len() {
        if str_eq(s, list[i]) {
            return true;
        }
        i += 1;
    }
    false
}

/// Whether a column of type `col` holds every key of type `pk`: an integer
/// column at least as wide, else the same type.
const fn same_key_kind(col: FieldType, pk: FieldType) -> bool {
    const fn int_width(t: FieldType) -> u8 {
        match t {
            FieldType::I16 => 2,
            FieldType::I32 => 4,
            FieldType::I64 => 8,
            _ => 0,
        }
    }
    let (c, p) = (int_width(col), int_width(pk));
    if c > 0 && p > 0 {
        return c >= p;
    }
    matches!(
        (col, pk),
        (FieldType::String, FieldType::String) | (FieldType::Uuid, FieldType::Uuid)
    )
}

/// `through = Model` checks, run by the derive at compile time. Each is the
/// rule the m2m manager relies on at run time. The valid form (the FKs point
/// back at `Post`, which names `PostTag`: no const cycle):
///
/// ```
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// No cascade on an end:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// No unique key over the link:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", display = "role")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// A required extra column `add` cannot fill:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20)]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// Soft delete on the through model:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
///     #[rustango(soft_delete)]
///     pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
/// }
/// fn main() {}
/// ```
///
/// `auto_create` next to a model:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id", auto_create = false))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// A `src` column narrower than the key it stores:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(fk = "dt_post", on = "id", on_delete = "cascade")]
///     pub post_id: i32,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// A `src` FK to a column other than the primary key:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(fk = "dt_post", on = "code", on_delete = "cascade")]
///     pub post_id: i64,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// No cascade on the `dst` end:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// A `dst` FK to another table than `to`:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(fk = "dt_post", on = "id", on_delete = "cascade")]
///     pub tag_id: i64,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// A `dst` key `set` cannot read back:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(fk = "dt_tag", on = "id", on_delete = "cascade")]
///     pub tag_id: bool,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn main() {}
/// ```
///
/// A global scope on the through model:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id", global_scope(name = "x", apply = all_rows))]
/// pub struct PostTag {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
///     #[rustango(max_length = 20, default = "'member'")]
///     pub role: String,
/// }
/// fn all_rows() -> rustango::core::WhereExpr {
///     rustango::core::WhereExpr::and_predicates(Vec::new())
/// }
/// fn main() {}
/// ```
///
/// A hand impl whose `TABLE` is not its `SCHEMA.table`:
///
/// ```compile_fail
/// use rustango::{sql::ForeignKey, Auto, Model};
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_tag")]
/// pub struct Tag { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post", m2m(name = "tags", to = "dt_tag", through = PostTag,
///     src = "post_id", dst = "tag_id"))]
/// pub struct Post { #[rustango(primary_key)] pub id: Auto<i64> }
/// #[derive(Model, Clone)]
/// #[rustango(table = "dt_post_tag", unique_together = "post_id, tag_id")]
/// pub struct Link {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     #[rustango(on_delete = "cascade")]
///     pub post_id: ForeignKey<Post, i64>,
///     #[rustango(on_delete = "cascade")]
///     pub tag_id: ForeignKey<Tag, i64>,
/// }
/// pub struct PostTag;
/// impl rustango::core::Model for PostTag {
///     const TABLE: &'static str = "dt_elsewhere";
///     const SCHEMA: &'static rustango::core::ModelSchema = <Link as rustango::core::Model>::SCHEMA;
/// }
/// fn main() {}
/// ```
#[doc(hidden)]
pub mod m2m_through {
    use super::{same_key_kind, str_eq, FieldType, ModelSchema, OnDeleteAction, Relation};

    /// `column` is a cascading `ForeignKey` to `table` and, when `end` is
    /// known, to its primary key with a matching key type.
    #[must_use]
    pub const fn end(
        through: &ModelSchema,
        column: &str,
        table: &str,
        end: Option<&ModelSchema>,
    ) -> bool {
        let Some(f) = through.field_by_column(column) else {
            return false;
        };
        let Some(Relation::Fk { to, on }) = f.relation else {
            return false;
        };
        if !str_eq(to, table) || !matches!(f.fk_on_delete, Some(OnDeleteAction::Cascade)) {
            return false;
        }
        match end {
            None => true,
            Some(end) => match end.primary_key() {
                Some(pk) => str_eq(on, pk.column) && same_key_kind(f.ty, pk.ty),
                None => false,
            },
        }
    }

    /// Every column but the two ends is one `add` can leave out or fill:
    /// serial, SQL default, nullable, generated, or stamped by the manager.
    #[must_use]
    pub const fn writable(through: &ModelSchema, src: &str, dst: &str) -> bool {
        let fields = through.fields;
        let mut i = 0;
        while i < fields.len() {
            let f = &fields[i];
            let end = str_eq(f.column, src) || str_eq(f.column, dst);
            let fillable = f.is_serial()
                || f.default.is_some()
                || f.nullable
                || f.generated_as.is_some()
                || f.is_auto_timestamp()
                || f.is_rust_side_uuid();
            if !end && !fillable {
                return false;
            }
            i += 1;
        }
        true
    }

    /// The manager's queries apply no soft delete and no global scope.
    #[must_use]
    pub const fn visible(through: &ModelSchema) -> bool {
        through.soft_delete_column.is_none() && through.global_scopes.is_empty()
    }

    /// `set` reads the old keys back to diff them: integers, strings, UUIDs.
    #[must_use]
    pub const fn decodable(through: &ModelSchema, dst: &str) -> bool {
        match through.field_by_column(dst) {
            Some(f) => matches!(
                f.ty,
                FieldType::I16
                    | FieldType::I32
                    | FieldType::I64
                    | FieldType::String
                    | FieldType::Uuid
            ),
            None => false,
        }
    }
}

/// Static description of a model.
///
/// `display` names the field to show when this model is the *target*
/// of a foreign key, so the admin renders that value instead of the
/// raw PK. Set it with `#[rustango(display = "field")]`. When `None`,
/// callers fall back to the primary key.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ModelSchema {
    pub name: &'static str,
    pub table: &'static str,
    /// The database (`MySQL`) or schema (`Postgres`; `SQLite`: an attached
    /// database) holding `table`, from `#[rustango(schema = "…")]`.
    /// `None` means the connection's default, which is every model
    /// before this existed. When set, every query names the table
    /// `<schema>.<table>`; columns stay `<table>.<column>`, since a
    /// qualified table is still exposed under its bare name.
    ///
    /// A logical name: physical as written, unless `[tenancy.schema_aliases]`
    /// maps it to each tenant's own sibling. Under tenancy a managed model
    /// needs that rule; a `managed = false` model does not. At most 63 bytes.
    ///
    /// ```compile_fail
    /// #[derive(rustango::Model)]
    /// #[rustango(
    ///     table = "doc_far",
    ///     schema = "a_schema_name_longer_than_the_sixty_three_bytes_postgres_keeps_x"
    /// )]
    /// pub struct Far {
    ///     #[rustango(primary_key)]
    ///     pub id: i64,
    /// }
    /// # fn main() {}
    /// ```
    pub table_schema: Option<&'static str>,
    /// A short hash of a runtime model's columns, written beside its table: a
    /// server with a statement prepared for the old column types must not use
    /// it for the new ones.
    pub(crate) shape: Option<&'static str>,
    pub fields: &'static [FieldSchema],
    pub display: Option<&'static str>,
    /// App label from `#[rustango(app = "blog")]`. When `None`,
    /// [`ModelEntry::resolved_app_label`] infers it from the module
    /// path.
    pub app_label: Option<&'static str>,
    /// Admin settings from `#[rustango(admin(...))]`. When `None`,
    /// admin code uses [`AdminConfig::DEFAULT`].
    pub admin: Option<&'static AdminConfig>,
    /// Column of the `#[rustango(soft_delete)]` field, if there is
    /// one. The admin then turns a DELETE into an UPDATE that sets
    /// this column to now, instead of a hard delete.
    pub soft_delete_column: Option<&'static str>,
    /// `true` when the model has `#[rustango(permissions)]`, so
    /// [`rustango::auth::permissions::auto_create_permissions`]
    /// seeds the four CRUD codenames (`table.add`, `table.change`,
    /// `table.delete`, `table.view`).
    pub permissions: bool,
    /// Which fields `#[rustango(audit(track = "…"))]` captures on
    /// each write.
    ///
    /// * `None` — no `audit` attribute, so the macro emits no audit
    ///   code. The admin still records changes for all fields.
    /// * `Some(&[])` — `audit` with no `track` list: every scalar
    ///   field is captured.
    /// * `Some(&["title", "body"])` — only these fields are captured,
    ///   both by the macro's write path and by the admin diff.
    pub audit_track: Option<&'static [&'static str]>,
    /// Many-to-many relations declared via
    /// `#[rustango(m2m(name = "…", to = "…", through = "…",
    ///                 src = "…", dst = "…"))]`.
    ///
    /// Each entry describes one junction table. The migration writer
    /// reads this to emit `CREATE TABLE` / `DROP TABLE` for them.
    pub m2m: &'static [M2MRelation],
    /// Indexes from `#[rustango(index)]` on a field, or
    /// `#[rustango(index("col1, col2"))]` on the struct for a
    /// composite one. The migration writer emits `CREATE INDEX` /
    /// `DROP INDEX` per entry.
    pub indexes: &'static [IndexSchema],
    /// Table-level CHECK constraints from
    /// `#[rustango(check(name = "…", expr = "…"))]`. Each becomes
    /// `ALTER TABLE … ADD CONSTRAINT "name" CHECK (expr)` after the
    /// table is created.
    pub check_constraints: &'static [CheckConstraint],
    /// Table-level `EXCLUDE` constraints from
    /// `#[rustango(exclude(name = "…", using = "gist", elements =
    /// "col WITH op, col WITH op", where = "…"))]`.
    ///
    /// Each becomes `ALTER TABLE … ADD CONSTRAINT "name" EXCLUDE
    /// USING <using> (<elements>) [WHERE (<expr>)]` on Postgres. On
    /// MySQL and SQLite the writer emits nothing and logs a warning.
    /// Use it for "no two rows in group X may overlap in column Y",
    /// such as room bookings or calendar holds.
    pub exclusion_constraints: &'static [ExclusionConstraint],
    /// `default_permissions`: which CRUD codenames
    /// (`"add"`, `"change"`, `"delete"`, `"view"`) are auto-created
    /// when [`Self::permissions`] is `true`. An empty slice means
    /// **all four**.
    ///
    /// Set `#[rustango(default_permissions = "view,change")]` to drop
    /// `add` and `delete` on a read-mostly model. See also
    /// [`Self::extra_permissions`], which adds codenames without
    /// removing any CRUD ones.
    pub default_permissions: &'static [&'static str],
    /// Composite foreign keys from
    /// `#[rustango(fk_composite(name = "...", to = "...", on = (...),
    /// from = (...)))]`. Each maps a tuple of source columns to a
    /// tuple of target columns. Single-column FKs stay on
    /// [`FieldSchema::relation`], so the single-FK machinery for
    /// admin display, snapshot diff and DDL is untouched.
    pub composite_relations: &'static [CompositeFkRelation],
    /// Generic ("any model") foreign keys from
    /// `#[rustango(generic_fk(name = "...", ct_column = "...",
    /// pk_column = "..."))]`. Each pairs a `content_type_id` column
    /// with an `object_pk` column.
    pub generic_relations: &'static [GenericRelation],
    /// Where this model's table lives in a tenancy deployment: the
    /// registry database or each tenant's storage.
    ///
    /// `makemigrations` uses it to write separate registry-scoped and
    /// tenant-scoped migration files. One mixed file breaks when
    /// applied to a tenant schema, because registry tables then
    /// resolve to the wrong place through `search_path`.
    ///
    /// Set it with `#[rustango(scope = "registry")]`; the default is
    /// [`ModelScope::Tenant`]. Single-tenant projects can ignore it.
    pub scope: ModelScope,
    /// Default ordering from `#[rustango(default_order = "...")]`.
    /// Each tuple is `(column_name, desc)`, where `desc = true` sorts
    /// descending.
    ///
    /// **It is not applied automatically.** Callers must chain
    /// `QuerySet::with_default_order()`. An always-on default order is
    /// a trap: even `.count()` and `.exists()` would pay for a sort.
    pub default_order: &'static [(&'static str, bool)],
    /// `true` when a SQL **view**, not a table, backs the model. Set
    /// it with `#[rustango(view)]`. View-backed models stay out of the
    /// migration snapshot, so `makemigrations` and `migrate` never
    /// emit `CREATE TABLE` or `DROP TABLE` for them; the operator owns
    /// the view. Reads work as usual.
    pub is_view: bool,
    /// `verbose_name`: a readable singular label for
    /// the model, from `#[rustango(verbose_name = "blog post")]`. Used
    /// in admin headers, breadcrumbs and "Add `<X>`" buttons. When
    /// `None`, fall back to [`Self::name`].
    pub verbose_name: Option<&'static str>,
    /// `verbose_name_plural`: the plural of
    /// [`Self::verbose_name`], from
    /// `#[rustango(verbose_name_plural = "blog posts")]`. Used in
    /// admin list headings. When `None`, callers add an `s`.
    pub verbose_name_plural: Option<&'static str>,
    /// `managed`. `true`, the default, means
    /// rustango owns the table and migrations create, alter and drop
    /// it as the struct changes. `false` means the operator owns it:
    /// snapshots skip it, so migrations never touch it. Reads and
    /// writes still work, assuming the schema matches.
    ///
    /// Set it with `#[rustango(managed = false)]` for a table owned by
    /// another team, pipeline or legacy database that you want to
    /// query but not re-create.
    pub managed: bool,
    /// `db_table_comment`: free text attached to
    /// the table, from `#[rustango(db_table_comment = "free text")]`.
    /// The migration writer emits it per dialect:
    ///
    /// - Postgres: `COMMENT ON TABLE "<t>" IS '...'` after the table
    /// - MySQL: an inline `COMMENT='...'` trailer
    /// - SQLite: nothing, since it has no table comments
    ///
    /// Useful for ops tooling that reads the catalog comment.
    pub db_table_comment: Option<&'static str>,
    /// `default_related_name`: the accessor name a
    /// reverse-relation manager uses when an FK or M2M field does not
    /// set `related_name`. Rustango does not generate reverse
    /// managers, so this is metadata only.
    ///
    /// Set it with
    /// `#[rustango(default_related_name = "snake_case_name")]`. The
    /// macro checks it is a snake_case ASCII identifier, so it is
    /// safe to use as a Rust ident.
    pub default_related_name: Option<&'static str>,
    /// `base_manager_name`: the manager type
    /// `<instance>.<relation>_set` would use. This is not
    /// `default_manager_name`, which is what `Model.objects` returns.
    ///
    /// Set it with `#[rustango(base_manager_name = "ManagerExt")]`.
    /// Metadata only, like `default_related_name`.
    pub base_manager_name: Option<&'static str>,
    /// `required_db_vendor`: the backend this model
    /// is meant to run on, from
    /// `#[rustango(required_db_vendor = "postgres|mysql|sqlite")]`.
    /// `manage check --deploy` warns when the active backend differs,
    /// so a forgotten `DATABASE_URL` shows up at deploy time and not
    /// on the first request that hits a PG-only feature.
    ///
    /// The macro normalises aliases: `"postgresql"` and `"pg"` become
    /// `"postgres"`, `"mariadb"` becomes `"mysql"`, `"sqlite3"`
    /// becomes `"sqlite"`. `None` means any backend is fine.
    pub required_db_vendor: Option<&'static str>,
    /// `required_db_features`: capability tokens
    /// this model needs, such as `"json_extract"` or
    /// `"window_functions"`. Set them with
    /// `#[rustango(required_db_features = "tok1, tok2")]`.
    ///
    /// `manage check --deploy` warns when `Dialect::supports(token)`
    /// is `false`. It is finer-grained than `required_db_vendor` and
    /// works together with it. An empty slice needs nothing special.
    pub required_db_features: &'static [&'static str],
    /// `order_with_respect_to`: the FK field this model's rows are
    /// ordered relative to. Metadata only — no `_order` column or
    /// reordering UI is generated. Set it with
    /// `#[rustango(order_with_respect_to = "parent_fk")]`.
    pub order_with_respect_to: Option<&'static str>,
    /// `proxy`: `true` when this model reuses
    /// another struct's table. Set it with `#[rustango(proxy)]`.
    ///
    /// `makemigrations` then skips `CreateTable` for this entry,
    /// because the other struct owns the table.
    ///
    /// The admin still treats every model as table-owning. For the
    /// same shape, use the [`crate::orm::inheritance`] extension-trait pattern.
    pub proxy: bool,
    /// `get_latest_by`: the field
    /// `QuerySet::latest_default()` and `earliest_default()` sort on
    /// when the caller names none. Stored as `(column, descending)`;
    /// the macro splits off a leading `-`.
    ///
    /// Set it with `#[rustango(get_latest_by = "created_at")]` or
    /// `#[rustango(get_latest_by = "-priority")]`. When `None`, those
    /// methods return an error pointing at this attribute.
    pub get_latest_by: Option<(&'static str, bool)>,
    /// `extra_permissions`: extra permission codenames
    /// registered after the default `add/change/delete/view` set.
    /// Each tuple is `(codename, display_name)`, so an app can
    /// declare its own buckets like `("approve", "Can approve
    /// posts")`.
    ///
    /// Set them with
    /// `#[rustango(extra_permissions = "approve:Can approve, archive:Can archive")]`,
    /// the same `codename:label` shape as `choices`.
    pub extra_permissions: &'static [(&'static str, &'static str)],
    /// **Global scopes**: filters added to every
    /// [`crate::query::QuerySet`] for this model. Each entry pairs a
    /// name with a function that returns a
    /// [`crate::core::WhereExpr`] at query-build time.
    ///
    /// An empty slice adds nothing, so every queryset starts
    /// unfiltered. Otherwise each queryset behaves like
    /// `qs.filter(<scope_expr>)` unless the caller chains
    /// [`crate::query::QuerySet::without_global_scope`] or
    /// [`crate::query::QuerySet::without_global_scopes`].
    ///
    /// Set them with repeated
    /// `#[rustango(global_scope(name = "...", apply = fn_path))]`,
    /// where `fn_path` names a `fn() -> WhereExpr` in scope. A
    /// `#[rustango(soft_delete)]` model also gets the implicit
    /// [`GlobalScope::SOFT_DELETE`] scope, which is not listed here.
    ///
    /// `ViewSet` and the template views apply them too. The admin does
    /// not, so staff can reach every row; narrow it with
    /// `register_queryset_scope!`.
    pub global_scopes: &'static [GlobalScope],
    /// Which generic surfaces may serve this table, from
    /// `#[rustango(access = "open" | "admin_only" | "own_pages" | "never")]`. `None`
    /// (undeclared) serves as [`TableAccess::Open`]; see [`Self::table_access`].
    pub access: Option<TableAccess>,
    /// `#[rustango(temporary)]`: the table lives on one
    /// [`crate::sql::TempConn`], so migrations and the registry never see it.
    pub temporary: bool,
}

/// Whether `table` carries the `tmp_` prefix kept for temporary tables, so a
/// temp table never shares a name with a registered one.
pub(crate) const fn is_temp_table_name(table: &str) -> bool {
    let (t, p) = (table.as_bytes(), b"tmp_");
    t.len() >= p.len() && t[0] == p[0] && t[1] == p[1] && t[2] == p[2] && t[3] == p[3]
}

/// Whether `table` is one of the framework's own: `rustango_` after any
/// leading underscores, in any ASCII case.
pub(crate) const fn is_framework_table(table: &str) -> bool {
    let (t, p) = (table.as_bytes(), b"rustango_");
    let mut at = 0;
    while at < t.len() && t[at] == b'_' {
        at += 1;
    }
    let mut i = 0;
    while i < p.len() {
        if at + i >= t.len() || t[at + i].to_ascii_lowercase() != p[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// `name`, which must be an [`is_framework_table`]: a table the framework
/// creates without a model takes its name through here, or is not protected.
pub(crate) const fn framework_table(name: &'static str) -> &'static str {
    assert!(
        is_framework_table(name),
        "a framework table starts with `rustango_`, after any underscores"
    );
    name
}

/// One auto-applied query filter, from
/// `#[rustango(global_scope(name = "...", apply = fn))]` on the model
/// struct. It is folded into every [`crate::query::QuerySet`] for
/// that model.
///
/// `apply` runs at query-compile time, so it can read current state
/// such as `chrono::Utc::now()` for a "published before now" scope.
/// Keep it cheap: it runs once per `compile()`.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct GlobalScope {
    /// Name that
    /// [`crate::query::QuerySet::without_global_scope`] uses to opt
    /// out of this one scope. Keep it unique within the model's
    /// `global_scopes`. Rustango does not check that, but a duplicate
    /// name makes the opt-out ambiguous.
    pub name: &'static str,
    /// Called at query-compile time. Returns the `WhereExpr` that is
    /// ANDed into the WHERE clause. It is a plain `fn`, not a
    /// closure, so the declaration fits in a `const` slice.
    pub apply: fn() -> WhereExpr,
}

impl GlobalScope {
    /// Name of the implicit scope that hides the trashed rows of a
    /// `#[rustango(soft_delete)]` model; `QuerySet::with_trashed` lifts it.
    pub const SOFT_DELETE: &'static str = "soft_delete";

    /// A scope named `name` whose filter `apply` builds.
    #[must_use]
    pub const fn new(name: &'static str, apply: fn() -> WhereExpr) -> Self {
        Self { name, apply }
    }
}

impl ModelSchema {
    /// Every global scope's filter, the implicit soft-delete one last,
    /// minus the scopes named in `skip`.
    pub(crate) fn global_scope_exprs(&self, skip: &[&str]) -> Vec<WhereExpr> {
        let mut all: Vec<_> = self
            .global_scopes
            .iter()
            .filter(|s| !skip.contains(&s.name))
            .map(|s| (s.apply)())
            .collect();
        if !skip.contains(&GlobalScope::SOFT_DELETE) {
            all.extend(self.liveness(false).map(WhereExpr::Predicate));
        }
        all
    }

    /// `<col> IS NULL` (live) or `IS NOT NULL` (trashed) on the
    /// `#[rustango(soft_delete)]` column; `None` without one.
    pub(crate) fn liveness(&self, trashed: bool) -> Option<Filter> {
        Some(Filter {
            column: self.soft_delete_column?,
            op: crate::core::Op::IsNull,
            value: SqlValue::Bool(!trashed),
        })
    }

    /// `where_clause` ANDed with every global scope, soft delete included.
    /// For queries built straight from the schema rather than through a `QuerySet`.
    #[must_use]
    pub fn with_global_scopes(&self, where_clause: WhereExpr) -> WhereExpr {
        let mut all = self.global_scope_exprs(&[]);
        if all.is_empty() {
            return where_clause;
        }
        if !matches!(&where_clause, WhereExpr::And(v) if v.is_empty()) {
            all.push(where_clause);
        }
        WhereExpr::And(all)
    }
}

impl ModelSchema {
    /// `true` when migrations create and alter this model's table:
    /// not a view, not `managed = false`, not a proxy of another model,
    /// not a temporary table.
    #[must_use]
    pub const fn owns_table(&self) -> bool {
        !self.is_view && self.managed && !self.proxy && !self.temporary
    }

    /// A table-backed, tenant-scoped, `managed` model with no fields
    /// and every option off or empty. Set the rest by assigning
    /// fields; nested slices go in their own `const`, because a
    /// borrow inside a statement is not extended to `'static`:
    ///
    /// ```
    /// use rustango::core::{FieldSchema, FieldType, ModelSchema};
    ///
    /// const POST: &ModelSchema = &{
    ///     const FIELDS: &[FieldSchema] = &[FieldSchema::new("id", "id", FieldType::I64)];
    ///     let mut s = ModelSchema::new("Post", "post");
    ///     s.fields = FIELDS;
    ///     s
    /// };
    /// ```
    #[must_use]
    pub const fn new(name: &'static str, table: &'static str) -> Self {
        assert!(
            !is_temp_table_name(table),
            "the `tmp_` table prefix is for `#[rustango(temporary)]` models only"
        );
        Self {
            name,
            table,
            table_schema: None,
            shape: None,
            fields: &[],
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            permissions: false,
            audit_track: None,
            m2m: &[],
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        }
    }

    /// Readable singular label: `verbose_name` if set, else the Rust
    /// struct name. Renderers should call this instead of repeating
    /// the fallback.
    #[must_use]
    pub fn display_label(&self) -> &'static str {
        self.verbose_name.unwrap_or(self.name)
    }

    /// Readable plural label: `verbose_name_plural` if set, else the
    /// singular label plus `"s"`. It returns an owned `String`
    /// because that fallback cannot be `&'static`.
    #[must_use]
    pub fn display_label_plural(&self) -> String {
        if let Some(plural) = self.verbose_name_plural {
            return plural.to_owned();
        }
        let base = self.verbose_name.unwrap_or(self.name);
        format!("{base}s")
    }
}

impl ModelSchema {
    /// Add the server-assigned columns a schema-built INSERT leaves out; a
    /// column already there keeps its value.
    pub(crate) fn stamp_insert(&self, columns: &mut Vec<&'static str>, values: &mut Vec<SqlValue>) {
        let now = Utc::now();
        for field in self.scalar_fields() {
            if columns.contains(&field.column) {
                continue;
            }
            if let Some(v) = field.insert_stamp(now) {
                columns.push(field.column);
                values.push(v);
            }
        }
    }

    /// The declared [`Self::access`], or [`TableAccess::Open`] when undeclared.
    #[must_use]
    pub fn table_access(&self) -> TableAccess {
        self.access.unwrap_or(TableAccess::Open)
    }
}

/// Who may serve a model's table, for every operation: list, detail,
/// create, update and delete alike. Ordered from least to most strict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum TableAccess {
    /// Any generic surface: the admin, a ViewSet, a template view.
    Open,
    /// Only the admin: credentials, SSO configuration, grants, operator and admin users.
    AdminOnly,
    /// No generic surface, the admin's own pages included; the admin shows the
    /// [custom views](crate::register_admin_view) registered on the table, by its codenames.
    OwnPages,
    /// No generic surface, the admin included: only the table's own flows touch it.
    Never,
}

/// Where a model's table lives in a tenancy deployment. The
/// model-side twin of [`crate::migrate::MigrationScope`], so the
/// migration generator can route each change to the right scoped
/// file without touching runtime schema discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ModelScope {
    /// Lives in the registry database, shared across tenants, with
    /// one row per tenant or per operator. `Org` and `Operator` are
    /// examples.
    ///
    /// A migration touching these tables MUST run as
    /// `MigrationScope::Registry`. Otherwise `migrate-tenants`
    /// re-applies it per tenant, and constraint names collide with
    /// the registry copy through `search_path`.
    Registry,
    /// Lives in each tenant's schema or database. This is the
    /// default, and covers nearly all user models and most framework
    /// ones. `makemigrations` emits them as `MigrationScope::Tenant`,
    /// and `migrate-tenants` applies them to every active org.
    #[default]
    Tenant,
}

impl ModelScope {
    /// Parse a scope for snapshot loading and attribute parsing.
    /// Accepts `"registry"` and `"tenant"`, ignoring case. Anything
    /// else gives `None`.
    #[must_use]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "registry" => Some(Self::Registry),
            "tenant" => Some(Self::Tenant),
            _ => None,
        }
    }

    /// String form for snapshot JSON / error messages.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Registry => "registry",
            Self::Tenant => "tenant",
        }
    }
}

/// One table-level CHECK constraint, from
/// `#[rustango(check(name = "name", expr = "raw_sql"))]`. The
/// expression goes into the DDL as written, so quote literals and
/// name columns yourself.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct CheckConstraint {
    /// Constraint name used in `ALTER TABLE … ADD CONSTRAINT "name"`.
    pub name: &'static str,
    /// Raw SQL boolean expression placed inside `CHECK ( … )`.
    pub expr: &'static str,
}

impl CheckConstraint {
    /// A `CHECK (expr)` constraint named `name`.
    #[must_use]
    pub const fn new(name: &'static str, expr: &'static str) -> Self {
        Self { name, expr }
    }
}

/// One Postgres `EXCLUDE` constraint.
/// **PG only**: MySQL and SQLite have no
/// equivalent, so the migration writer skips it there and logs a
/// `tracing::warn!`, and the rest of the migration still applies.
///
/// Declare it with `#[rustango(exclude(name = "x", using = "gist",
/// elements = "col WITH op, col WITH op", where = "raw_sql"))]`. For
/// "no two bookings of the same room may overlap in time":
///
/// ```ignore
/// #[rustango(exclude(
///     name = "no_overlap",
///     using = "gist",
///     elements = "room_id WITH =, during WITH &&",
/// ))]
/// ```
///
/// which renders as `ALTER TABLE … ADD CONSTRAINT "no_overlap" EXCLUDE
/// USING gist ("room_id" WITH =, "during" WITH &&)`.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ExclusionConstraint {
    /// Constraint name used in `ALTER TABLE … ADD CONSTRAINT "name"`.
    pub name: &'static str,
    /// Index method (`gist`, `btree_gist`, `spgist`). The macro
    /// defaults to `"gist"`, because most exclusion constraints need
    /// its range-overlap support.
    pub using: &'static str,
    /// `(column, operator)` pairs in declaration order. The operator
    /// is the PG comparison for that column: usually `=` for
    /// equality, `&&` for range overlap, `@>` for containment.
    pub elements: &'static [(&'static str, &'static str)],
    /// Optional `WHERE` predicate that limits the constraint to some
    /// rows, such as only active bookings. `None` applies it to all.
    pub where_clause: Option<&'static str>,
}

impl ExclusionConstraint {
    /// A constraint over every row (`where_clause: None`).
    #[must_use]
    pub const fn new(
        name: &'static str,
        using: &'static str,
        elements: &'static [(&'static str, &'static str)],
    ) -> Self {
        Self {
            name,
            using,
            elements,
            where_clause: None,
        }
    }
}

/// One `CREATE INDEX` for the migration writer.
///
/// Declare it with:
/// - `#[rustango(index)]` on a field, for a single-column index
/// - `#[rustango(index("col1, col2"))]` on the struct, for a
///   composite one
///
/// Both forms take `unique` and `name` sub-attributes.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct IndexSchema {
    /// Index name used in `CREATE INDEX "name"` and `DROP INDEX "name"`.
    /// Auto-generated as `{table}_{col}_idx` when not supplied.
    pub name: &'static str,
    /// SQL column names included in the index, in order.
    pub columns: &'static [&'static str],
    /// `true` for `CREATE UNIQUE INDEX`.
    pub unique: bool,
    /// Access method, which becomes the `USING <method>` clause.
    /// Defaults to [`IndexMethod::BTree`].
    pub method: IndexMethod,
    /// Optional `WHERE <expr>` for a partial index — an index over
    /// only the rows that match. `None` emits a plain index.
    ///
    /// PG and SQLite support partial indexes natively. **MySQL does
    /// not**: it accepts the SQL but ignores the filter, so the index
    /// also rejects duplicates outside the intended subset.
    pub where_clause: Option<&'static str>,
    /// Covering-index columns. PG 11+ supports
    /// `CREATE INDEX … (key_cols) INCLUDE (non_key_cols)`, where the
    /// non-key columns sit in the index leaf so an index-only scan
    /// can read them without touching the heap. Set it with
    /// `include = "col1, col2"`.
    ///
    /// MySQL has no equivalent, so the writer drops the clause and
    /// logs a `tracing::warn!`. SQLite ignores it. An empty slice
    /// means no covering columns.
    pub include: &'static [&'static str],
}

impl IndexSchema {
    /// A plain, non-unique B-tree index over `columns`.
    #[must_use]
    pub const fn new(name: &'static str, columns: &'static [&'static str]) -> Self {
        Self {
            name,
            columns,
            unique: false,
            method: IndexMethod::BTree,
            where_clause: None,
            include: &[],
        }
    }
}

/// Index access method, the `USING <method>` in `CREATE INDEX`.
/// Covers the Postgres index types plus the default B-tree.
///
/// ## Backend support
/// - **Postgres**: all variants. `Bloom` needs `CREATE EXTENSION
///   bloom`.
/// - **MySQL**: only `BTree`, plus `Hash` on the MEMORY engine.
///   Anything else falls back to btree at emit time, so the index
///   still works.
/// - **SQLite**: btree only; it has no `USING` clause, so other
///   methods are dropped at emit time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum IndexMethod {
    /// Default B-tree. Every backend supports it.
    #[default]
    BTree,
    /// Generalized Inverted Index, for full-text search, JSONB keys
    /// and array containment. **PG only**.
    Gin,
    /// Generalized Search Tree, for geometric, full-text, range and
    /// trigram queries. **PG only**.
    Gist,
    /// Block Range Index: a compact summary for very large tables
    /// whose rows follow physical storage order, such as time-series
    /// or log tables. **PG only**.
    Brin,
    /// Space-Partitioned GiST, for unbalanced structures such as
    /// quadtrees, k-d trees and suffix trees. **PG only**.
    SpGist,
    /// Hash index: equality lookups only, smaller than a btree. PG
    /// has WAL-logged it since 10; MySQL allows it on MEMORY only.
    Hash,
    /// Bloom filter index: multi-column equality with a tunable
    /// false-positive rate. **PG only**, needs the `bloom` extension.
    Bloom,
}

impl IndexMethod {
    /// Stable lower-case token for snapshot serialization +
    /// `USING <token>` emission.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BTree => "btree",
            Self::Gin => "gin",
            Self::Gist => "gist",
            Self::Brin => "brin",
            Self::SpGist => "spgist",
            Self::Hash => "hash",
            Self::Bloom => "bloom",
        }
    }

    /// Parse from the lower-case token used in snapshot JSON. Unknown
    /// values fall back to [`Self::BTree`] so older snapshots that
    /// pre-date this addition keep deserializing cleanly.
    #[must_use]
    pub fn from_token(s: &str) -> Self {
        match s {
            "gin" => Self::Gin,
            "gist" => Self::Gist,
            "brin" => Self::Brin,
            "spgist" => Self::SpGist,
            "hash" => Self::Hash,
            "bloom" => Self::Bloom,
            _ => Self::BTree,
        }
    }

    /// `true` when this method only works on Postgres.
    #[must_use]
    pub const fn is_postgres_only(self) -> bool {
        matches!(
            self,
            Self::Gin | Self::Gist | Self::Brin | Self::SpGist | Self::Bloom
        )
    }
}

/// Per-model admin settings.
/// The `Model` derive fills it in from `#[rustango(admin(...))]`.
///
/// Every field's default — an empty slice or zero — means "use the
/// framework default", so you only set what you care about.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct AdminConfig {
    /// Columns on the list view, in order. An empty slice shows every
    /// scalar field in declaration order. An FK column renders the
    /// target's display value when that model is in the admin too.
    pub list_display: &'static [&'static str],
    /// Fields the admin's `?q=` box searches, in order. An empty
    /// slice falls back to [`ModelSchema::searchable_fields`].
    pub search_fields: &'static [&'static str],
    /// Page size on the list view. `0` uses the admin default of 50.
    pub list_per_page: usize,
    /// List-view ordering, as `(field_name, desc)` pairs. An empty slice
    /// uses the model's `default_order`; the PK always breaks ties.
    pub ordering: &'static [(&'static str, bool)],
    /// Field names the edit form renders as locked inputs. The admin
    /// also leaves them out of the values it writes back.
    pub readonly_fields: &'static [&'static str],
    /// Fields shown as facet filters beside the list view. Each gets
    /// a card of its distinct values, and clicking one toggles
    /// `?<col>=<value>` in the URL. An empty slice shows no facets.
    pub list_filter: &'static [&'static str],
    /// Bulk actions above the list view. Each name is a built-in or
    /// registered handler that receives the selected row PKs;
    /// `"delete_selected"` is built in. An empty slice hides the
    /// action picker.
    pub actions: &'static [&'static str],
    /// Field groups on the create and edit form. Each [`Fieldset`]
    /// becomes a `<fieldset><legend>title</legend>…</fieldset>` block,
    /// in order. An empty slice puts every visible field in one
    /// unnamed group.
    pub fieldsets: &'static [Fieldset],
    /// `list_display_links`: which [`Self::list_display`]
    /// columns link to the row's detail view. Each named cell is
    /// wrapped in an `<a href=…>`, so an operator can click the title
    /// directly. An empty slice leaves the trailing "View" column as
    /// the only link.
    pub list_display_links: &'static [&'static str],
    /// `search_help_text`: a short caption beside the
    /// list view's search box, such as `"by title and author"`, so
    /// operators know what the search matches. An empty string hides
    /// it.
    pub search_help_text: &'static str,
    /// `actions_on_top`, default `true`. Set `false` to
    /// hide the action bar above the table.
    pub actions_on_top: bool,
    /// `actions_on_bottom`, default `false`. Set `true`
    /// to add a second action bar below the table, which helps on
    /// long list pages.
    pub actions_on_bottom: bool,
    /// `date_hierarchy`: a date or datetime field shown
    /// as a clickable year / month / day drill-down strip above the
    /// list table. An empty string hides the strip.
    pub date_hierarchy: &'static str,
    /// `prepopulated_fields`: `target ← source(s)` rules
    /// for the change form's client-side slug JS. An empty slice
    /// fills nothing in.
    pub prepopulated_fields: &'static [PrepopulatedField],
    /// `raw_id_fields`: FK fields edited as a plain key input with a
    /// lookup link, not as a `<select>`. The link opens the target
    /// model's list view. An empty slice adds no link.
    pub raw_id_fields: &'static [&'static str],
    /// `autocomplete_fields`: FK fields whose
    /// change-form widget is always a typeahead. Typing fires
    /// `GET <admin>/<target>/__autocomplete?q=…`, which searches the
    /// target's `search_fields` and fills a `<datalist>`. Other FKs are a
    /// `<select>` until the target has too many rows.
    pub autocomplete_fields: &'static [&'static str],
    /// `list_select_related`: how the list view auto-joins FK
    /// columns.
    ///
    /// By default every visible FK is LEFT JOINed, so the cell shows
    /// the target's display value with no N+1 query. This setting
    /// tunes that per model.
    pub list_select_related: ListSelectRelated,
    /// `formfield_overrides`: per-field widget overrides
    /// for the change form, as `(field_name, widget_name)` pairs. An
    /// empty slice leaves every field on its `FieldType` default.
    ///
    /// Supported widget names (built-in):
    ///
    /// - `"password"` — `<input type="password">` for String fields
    /// - `"hidden"` — `<input type="hidden">` for any field
    /// - `"textarea"` — force a `<textarea>` for short String fields
    /// - `"text"` — force a one-line `<input type="text">` for String fields
    /// - `"color"` — `<input type="color">` for String fields
    /// - `"range"` — `<input type="range">` for integer fields
    /// - `"email"` — `<input type="email">` for String fields
    /// - `"url"` — `<input type="url">` for String fields
    /// - `"tel"` — `<input type="tel">` for String fields
    /// - `"search"` — `<input type="search">` for String fields
    ///
    /// The derive refuses any other name, and a field the model lacks. A
    /// widget that does not fit the field's type logs a warning and the
    /// field keeps its default.
    ///
    /// ```compile_fail
    /// #[derive(rustango::Model)]
    /// #[rustango(table = "doc_key", admin(formfield_overrides = "token:pasword"))]
    /// pub struct Key {
    ///     #[rustango(primary_key)]
    ///     pub id: rustango::Auto<i64>,
    ///     #[rustango(max_length = 50)]
    ///     pub token: String,
    /// }
    /// # fn main() {}
    /// ```
    pub formfield_overrides: &'static [(&'static str, &'static str)],
}

/// The one list of `formfield_overrides` widgets. The derive points at the
/// `widget_names` items, so a typo does not compile.
macro_rules! widget_names {
    ($($name:ident),* $(,)?) => {
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub mod widget_names {
            $(pub const $name: &str = stringify!($name);)*
        }

        #[cfg(all(test, feature = "admin"))]
        pub(crate) const WIDGETS: &[&str] = &[$(stringify!($name)),*];
    };
}

widget_names! {
    password, hidden, textarea, text, color, range, email, url, tel, search,
}

/// The auto-JOIN policy for FK columns on the admin list view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ListSelectRelated {
    /// The default: join every visible FK, so list cells show the
    /// target's display value in one round trip.
    All,
    /// Join nothing; FK cells show the raw PK. Good when
    /// `list_display` leaves FK columns out anyway.
    None,
    /// Join only the named FK fields. The rest show their raw PK.
    Only(&'static [&'static str]),
}

/// One `prepopulated_fields` rule: `target ← source(s)`. The admin
/// form adds JS that watches `input` events on each source field and
/// rewrites the target from a slugified join of their values — for
/// example `slug` filled in from `title` as you type.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct PrepopulatedField {
    /// Field to fill in, such as `"slug"`.
    pub target: &'static str,
    /// Source fields feeding the slug, in order, such as
    /// `&["title"]` or `&["section", "title"]`.
    pub sources: &'static [&'static str],
}

impl PrepopulatedField {
    /// Fills `target` from the slugified `sources`.
    #[must_use]
    pub const fn new(target: &'static str, sources: &'static [&'static str]) -> Self {
        Self { target, sources }
    }
}

/// One group of fields on a create or edit form.
///
/// An empty `title` renders no `<legend>`, which gives a single-group
/// form with no section header.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Fieldset {
    /// Section title shown as `<legend>`. Empty string suppresses it.
    pub title: &'static str,
    /// Fields in this group, in render order. Each name must match a
    /// scalar field on the model.
    pub fields: &'static [&'static str],
}

impl Fieldset {
    /// A fieldset titled `title`; an empty title renders no legend.
    #[must_use]
    pub const fn new(title: &'static str, fields: &'static [&'static str]) -> Self {
        Self { title, fields }
    }
}

impl AdminConfig {
    /// Config for a model with no `#[rustango(admin(...))]`: every
    /// setting takes the framework default. Start a custom config from
    /// a copy of it and assign the fields you need.
    pub const DEFAULT: AdminConfig = AdminConfig {
        list_display: &[],
        search_fields: &[],
        list_per_page: 0,
        ordering: &[],
        readonly_fields: &[],
        list_filter: &[],
        actions: &[],
        fieldsets: &[],
        list_display_links: &[],
        search_help_text: "",
        actions_on_top: true,
        actions_on_bottom: false,
        date_hierarchy: "",
        prepopulated_fields: &[],
        raw_id_fields: &[],
        autocomplete_fields: &[],
        list_select_related: ListSelectRelated::All,
        formfield_overrides: &[],
    };
}

impl ModelSchema {
    /// Look up a field by its Rust-side name.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&'static FieldSchema> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// Look up a field by its SQL column name.
    #[must_use]
    pub const fn field_by_column(&self, column: &str) -> Option<&'static FieldSchema> {
        let fields: &'static [FieldSchema] = self.fields;
        let mut i = 0;
        while i < fields.len() {
            if str_eq(fields[i].column, column) {
                return Some(&fields[i]);
            }
            i += 1;
        }
        None
    }

    /// Whether a form or request body may set `field` in `kind`:
    /// [`FieldSchema::accepts_input`], and not the soft-delete column, which
    /// only a delete or a restore stamps.
    #[must_use]
    pub fn takes_input(&self, field: &FieldSchema, kind: WriteKind) -> bool {
        field.accepts_input(kind) && self.soft_delete_column != Some(field.column)
    }

    /// Look up a field by its Rust name, else by its SQL column: the one
    /// rule for the builders that took columns before field names.
    #[must_use]
    pub fn field_by_name_or_column(&self, name: &str) -> Option<&'static FieldSchema> {
        self.field(name).or_else(|| self.field_by_column(name))
    }

    /// [`Self::field_by_name_or_column`]'s column, or `UnknownField`.
    ///
    /// # Errors
    /// [`super::QueryError::UnknownField`] when no field matches.
    pub fn resolve_column(&self, name: &str) -> Result<&'static str, QueryError> {
        self.field_by_name_or_column(name)
            .map(|f| f.column)
            .ok_or_else(|| QueryError::UnknownField {
                model: self.name,
                field: name.to_owned(),
            })
    }

    /// The primary-key field, if any. Returns the first `primary_key = true` field.
    #[must_use]
    pub const fn primary_key(&self) -> Option<&'static FieldSchema> {
        let fields: &'static [FieldSchema] = self.fields;
        let mut i = 0;
        while i < fields.len() {
            if fields[i].primary_key {
                return Some(&fields[i]);
            }
            i += 1;
        }
        None
    }

    /// Whether a unique key covers a subset of `ends`, the columns naming one
    /// m2m link: a pk or unique column, or a unique index without `WHERE`.
    #[must_use]
    pub const fn has_link_key(&self, ends: &[&str]) -> bool {
        let fields: &'static [FieldSchema] = self.fields;
        let mut i = 0;
        while i < fields.len() {
            let f = &fields[i];
            if (f.primary_key || f.unique) && str_in(f.column, ends) {
                return true;
            }
            i += 1;
        }
        let indexes: &'static [IndexSchema] = self.indexes;
        let mut i = 0;
        while i < indexes.len() {
            let ix = &indexes[i];
            if ix.unique && ix.where_clause.is_none() {
                let mut all = true;
                let mut c = 0;
                while c < ix.columns.len() {
                    all = all && str_in(ix.columns[c], ends);
                    c += 1;
                }
                if all {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    /// The primary key's column, in a const context: what a `ForeignKey<T>` references.
    #[must_use]
    pub const fn pk_column(&self) -> Option<&'static str> {
        let mut i = 0;
        while i < self.fields.len() {
            if self.fields[i].primary_key {
                return Some(self.fields[i].column);
            }
            i += 1;
        }
        None
    }

    /// `order` plus each primary-key column it lacks, ascending, so rows
    /// tied on the sort keys come back in the same order on every page. A
    /// model without a key has only its default order for that.
    #[must_use]
    #[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
    pub(crate) fn with_pk_tiebreak(&self, mut order: Vec<OrderItem>) -> Vec<OrderItem> {
        for pk in self.fields.iter().filter(|f| f.primary_key) {
            if !order.iter().any(|o| o.column_name() == Some(pk.column)) {
                order.push(OrderItem::column(pk.column, false));
            }
        }
        if self.primary_key().is_none() {
            for (name, desc) in self.default_order {
                let Some(f) = self.field(name).or_else(|| self.field_by_column(name)) else {
                    continue;
                };
                if !order.iter().any(|o| o.column_name() == Some(f.column)) {
                    order.push(OrderItem::column(f.column, *desc));
                }
            }
        }
        order
    }

    /// Iterator over all scalar (column-backed) fields.
    pub fn scalar_fields(&self) -> impl Iterator<Item = &'static FieldSchema> {
        self.fields.iter()
    }

    /// Field used to show this model as a foreign-key target.
    ///
    /// Returns the `#[rustango(display = "…")]` field, or the primary
    /// key when none is set. `None` only for the unusual model with
    /// neither.
    #[must_use]
    pub fn display_field(&self) -> Option<&'static FieldSchema> {
        if let Some(name) = self.display {
            return self.field(name);
        }
        self.primary_key()
    }

    /// Fields the admin's `?q=…` search covers.
    ///
    /// The rule of thumb: a `String` field with a `max_length` is
    /// probably a name or title. Uncapped strings such as bodies and
    /// descriptions are left out, so search stays cheap.
    pub fn searchable_fields(&self) -> impl Iterator<Item = &'static FieldSchema> {
        self.fields.iter().filter(|f| {
            matches!(f.ty, FieldType::String) && f.max_length.is_some() && f.relation.is_none()
        })
    }
}

/// Trait every `#[derive(Model)]` struct implements.
///
/// Carries the static `SCHEMA` so the registry and the query layer can
/// reach the model's metadata without an instance.
///
/// # Derive examples
///
/// A `reverse_has` / `generic_has` `self_pk_column` names a column of the model:
///
/// ```
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_post", reverse_has(name = "notes", child = "PostNote",
///     child_fk_column = "post_slug", self_pk_column = "slug"))]
/// pub struct Post {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
///     #[rustango(max_length = 50, unique)]
///     pub slug: String,
/// }
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_post_note")]
/// pub struct PostNote {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
///     #[rustango(max_length = 50)]
///     pub post_slug: String,
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_post", reverse_has(name = "notes", child = "PostNote",
///     child_fk_column = "post_slug", self_pk_column = "slgu"))]
/// pub struct Post {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
///     #[rustango(max_length = 50, unique)]
///     pub slug: String,
/// }
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_post_note")]
/// pub struct PostNote {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
///     #[rustango(max_length = 50)]
///     pub post_slug: String,
/// }
/// # fn main() {}
/// ```
///
/// `schema = "…"` names the database (`MySQL`) or schema holding a table that
/// is not on the connection's own; queries then name it `schema.table`.
/// With `[tenancy.schema_aliases]` set it is a logical name, and each
/// tenant's rule picks the physical one. Migrations manage such a table only
/// when that rule is set; otherwise mark it `managed = false`:
///
/// ```
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_kinds", schema = "config_db", managed = false)]
/// pub struct Kind {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
/// }
/// # fn main() {}
/// ```
///
/// A schema name follows the table-name rule, `[A-Za-z_][A-Za-z0-9_]*`:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_kinds", schema = "config-db", managed = false)]
/// pub struct Kind {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
/// }
/// # fn main() {}
/// ```
///
/// `save_if` takes one of the model's own typed columns and a value of its type:
///
/// ```no_run
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_sif_post")]
/// pub struct Post {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
///     pub version: i64,
/// }
/// async fn demo(p: &mut Post, pool: &rustango::sql::Pool) {
///     let _ = p.save_if(Post::version, 3_i64, pool).await;
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_sif_post")]
/// pub struct Post {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
///     pub version: i64,
/// }
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_sif_tag")]
/// pub struct Tag {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
///     pub version: i64,
/// }
/// async fn demo(p: &mut Post, pool: &rustango::sql::Pool) {
///     let _ = p.save_if(Tag::version, 3_i64, pool).await;
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_sif_post")]
/// pub struct Post {
///     #[rustango(primary_key)]
///     pub id: rustango::Auto<i64>,
///     pub version: i64,
/// }
/// async fn demo(p: &mut Post, pool: &rustango::sql::Pool) {
///     let _ = p.save_if(Post::version, "3", pool).await;
/// }
/// # fn main() {}
/// ```
pub trait Model: Sized + Send + Sync + 'static {
    const SCHEMA: &'static ModelSchema;

    /// `SCHEMA.table` without evaluating `SCHEMA`, so one model's schema can
    /// name another's table when the other points back. Must equal it.
    #[doc(hidden)]
    const TABLE: &'static str = Self::SCHEMA.table;

    /// Reverse-FK existence relations from
    /// `#[rustango(reverse_has(name, child, child_fk_column))]`. The
    /// macro overrides this; a model with none keeps the empty
    /// default.
    ///
    /// [`crate::query::QuerySet::where_has`] and
    /// [`crate::query::QuerySet::where_doesnt_have`] use it to turn a
    /// relation name into the correlated-subquery triple without a
    /// concrete `self`.
    fn reverse_relations() -> &'static [ReverseRelation] {
        &[]
    }

    /// Reverse **generic-FK** existence relations from
    /// `#[rustango(generic_has(name, child, ct_column, pk_column))]`.
    /// The macro overrides this; a model with none keeps the empty
    /// default.
    ///
    /// The relation-existence methods, such as
    /// [`crate::query::QuerySet::where_has`] and
    /// [`crate::query::QuerySet::annotate_count`], use it to resolve
    /// a content-type-discriminated child relation by name.
    fn generic_reverse_relations() -> &'static [GenericReverseRelation] {
        &[]
    }

    /// Audited runner for `QuerySet::update().execute`; the macro
    /// sets it on audited models.
    #[doc(hidden)]
    fn __rustango_audited_update() -> Option<AuditedUpdate> {
        None
    }

    /// Audited runner for a `DeleteQuery` built from a queryset, such as
    /// `Prunable`.
    #[doc(hidden)]
    fn __rustango_audited_delete() -> Option<AuditedDelete> {
        None
    }

    /// Audited `create` recorder for a schema-driven insert.
    #[doc(hidden)]
    fn __rustango_audited_create() -> Option<AuditedCreate> {
        None
    }

    /// Audited `update` recorder for a one-row update in a transaction.
    #[doc(hidden)]
    fn __rustango_audited_update_record() -> Option<AuditedUpdateRecord> {
        None
    }

    /// The audit entry of a row a write returned whole.
    #[doc(hidden)]
    fn __rustango_audited_row() -> Option<AuditedRow> {
        None
    }

    /// Audited reader for rows an FK cascade is about to delete.
    #[doc(hidden)]
    fn __rustango_audited_cascade() -> Option<AuditedCascade> {
        None
    }
}

/// Inventory entry submitted by the `#[derive(Model)]` macro for each model.
///
/// Internal API: end users should not construct these directly.
#[doc(hidden)]
#[non_exhaustive]
pub struct ModelEntry {
    pub schema: &'static ModelSchema,
    /// `module_path!()` at the registration site, such as
    /// `"my_app::blog::models"`. [`Self::resolved_app_label`] infers
    /// the app label from it when none is set.
    pub module_path: &'static str,
    audited_update: fn() -> Option<AuditedUpdate>,
    audited_delete: fn() -> Option<AuditedDelete>,
    audited_create: fn() -> Option<AuditedCreate>,
    audited_update_record: fn() -> Option<AuditedUpdateRecord>,
    audited_cascade: fn() -> Option<AuditedCascade>,
    audited_row: fn() -> Option<AuditedRow>,
}

impl ModelEntry {
    /// Registry entry; `module_path` is `module_path!()` at the model.
    #[must_use]
    pub const fn new(schema: &'static ModelSchema, module_path: &'static str) -> Self {
        Self {
            schema,
            module_path,
            audited_update: || None,
            audited_delete: || None,
            audited_create: || None,
            audited_update_record: || None,
            audited_cascade: || None,
            audited_row: || None,
        }
    }

    /// The model's audited runners, so schema-driven views can reach them.
    #[must_use]
    pub const fn with_audited(
        mut self,
        update: fn() -> Option<AuditedUpdate>,
        delete: fn() -> Option<AuditedDelete>,
    ) -> Self {
        self.audited_update = update;
        self.audited_delete = delete;
        self
    }

    /// The model's audited `create` recorder.
    #[must_use]
    pub const fn with_audited_create(mut self, create: fn() -> Option<AuditedCreate>) -> Self {
        self.audited_create = create;
        self
    }

    /// The model's audited one-row `update` recorder.
    #[must_use]
    pub const fn with_audited_update_record(
        mut self,
        record: fn() -> Option<AuditedUpdateRecord>,
    ) -> Self {
        self.audited_update_record = record;
        self
    }

    /// How the model records a row a write returned whole.
    #[must_use]
    pub const fn with_audited_row(mut self, row: fn() -> Option<AuditedRow>) -> Self {
        self.audited_row = row;
        self
    }

    /// The model's audited cascade reader.
    #[must_use]
    pub const fn with_audited_cascade(mut self, cascade: fn() -> Option<AuditedCascade>) -> Self {
        self.audited_cascade = cascade;
        self
    }

    /// Did the framework register this model, rather than a downstream
    /// crate? A project model on a `rustango_*` table overrides the framework's.
    #[must_use]
    pub(crate) fn is_framework(&self) -> bool {
        self.module_path == "rustango" || self.module_path.starts_with("rustango::")
    }

    /// The registered entry for `model`, matched by table and name.
    #[must_use]
    pub fn for_schema(model: &ModelSchema) -> Option<&'static Self> {
        inventory::iter::<Self>
            .into_iter()
            .find(|e| e.schema.table == model.table && e.schema.name == model.name)
    }

    /// Every registered entry on `table`: a custom user model sits beside
    /// the framework `User`, a proxy beside its base.
    pub(crate) fn on_table(table: &str) -> impl Iterator<Item = &'static Self> + '_ {
        inventory::iter::<Self>
            .into_iter()
            .filter(move |e| e.schema.table == table)
    }

    /// How this entry ranks as its table's owner, lowest first: a model that
    /// owns the table over a proxy or view, a project model over the
    /// framework's (a custom user model), then by path, never link order.
    pub(crate) fn owner_rank(&self) -> (bool, bool, &'static str, &'static str) {
        (
            !self.schema.owns_table(),
            self.is_framework(),
            self.module_path,
            self.schema.name,
        )
    }

    /// The owner of every registered table, by [`Self::owner_rank`].
    pub(crate) fn owners() -> &'static HashMap<&'static str, &'static Self> {
        static OWNERS: OnceLock<HashMap<&'static str, &'static ModelEntry>> = OnceLock::new();
        OWNERS.get_or_init(|| {
            let mut owners = HashMap::new();
            for e in inventory::iter::<Self> {
                owners
                    .entry(e.schema.table)
                    .and_modify(|held: &mut &'static Self| {
                        if e.owner_rank() < held.owner_rank() {
                            *held = e;
                        }
                    })
                    .or_insert(e);
            }
            owners
        })
    }

    /// The model that owns `table`; see [`Self::owner_rank`].
    #[must_use]
    pub fn for_table(table: &str) -> Option<&'static Self> {
        Self::owners().get(table).copied()
    }

    /// Audited `UPDATE` runner, `None` for a model without audit.
    #[must_use]
    pub fn audited_update(&self) -> Option<AuditedUpdate> {
        (self.audited_update)()
    }

    /// Audited `DELETE` runner, `None` for a model without audit.
    #[must_use]
    pub fn audited_delete(&self) -> Option<AuditedDelete> {
        (self.audited_delete)()
    }

    /// Audited one-row `update` recorder, `None` for a model without audit.
    #[must_use]
    pub fn audited_update_record(&self) -> Option<AuditedUpdateRecord> {
        (self.audited_update_record)()
    }

    /// The entry of a returned row, `None` for a model without audit.
    pub(crate) fn audited_row(&self) -> Option<AuditedRow> {
        (self.audited_row)()
    }

    /// Audited cascade reader, `None` for a model without audit.
    #[must_use]
    pub fn audited_cascade(&self) -> Option<AuditedCascade> {
        (self.audited_cascade)()
    }

    /// Audited `create` recorder, `None` for a model without audit.
    #[must_use]
    pub fn audited_create(&self) -> Option<AuditedCreate> {
        (self.audited_create)()
    }

    /// App label for this model: the `#[rustango(app = "...")]`
    /// override if set, else the first module segment after the crate
    /// root. For crate `my_app`:
    ///
    /// * `"my_app::blog::models"`  → `Some("blog")`
    /// * `"my_app::shop::models"`  → `Some("shop")`
    /// * `"my_app::models"`        → `None`
    /// * `"my_app"`                → `None`
    ///
    /// `None` means the model sits at the project root, not in an
    /// app. Used for per-app migration discovery, admin sidebar
    /// grouping and `manage makemigrations <app>`.
    #[must_use]
    pub fn resolved_app_label(&self) -> Option<&'static str> {
        if let Some(label) = self.schema.app_label {
            return Some(label);
        }
        infer_app_label_from_module_path(self.module_path)
    }
}

/// `true` for a [credential](FieldSchema::is_credential) or a field with a
/// `password` widget override. Its value is never echoed: forms render it empty,
/// lists and detail show only whether it is set, and the audit log records only that it changed.
#[cfg(any(feature = "admin", feature = "template_views"))]
#[must_use]
pub(crate) fn is_secret_field(admin_cfg: &AdminConfig, field: &FieldSchema) -> bool {
    field.is_credential()
        || admin_cfg
            .formfield_overrides
            .iter()
            .any(|(f, w)| *f == field.name && *w == "password")
}

/// What a user reads in place of a secret that has a value.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) const SECRET_SET: &str = "set";

/// The field that names a row of `target` to a user, in the admin and in
/// template views: its `display` field, or the primary key when that one is a
/// secret. `None` when both are: show [`SECRET_SET`], never the key.
#[cfg(any(feature = "admin", feature = "template_views"))]
#[must_use]
pub(crate) fn label_field(target: &ModelSchema) -> Option<&'static FieldSchema> {
    let cfg = target.admin.copied().unwrap_or(AdminConfig::DEFAULT);
    [target.display_field(), target.primary_key()]
        .into_iter()
        .flatten()
        .find(|f| !is_secret_field(&cfg, f))
}

/// Return the first module segment after the crate root, or `None`
/// when the model lives at the project root. Public so the admin, the
/// makemigrations CLI and `manage list-apps` all infer the app label
/// the same way.
#[must_use]
pub fn infer_app_label_from_module_path(path: &'static str) -> Option<&'static str> {
    let mut parts = path.split("::");
    let _crate_name = parts.next()?;
    let candidate = parts.next()?;
    // These segments still mean the project root: `models`, `views`
    // and `urls` are sibling files under `src/`, not apps.
    if matches!(candidate, "models" | "views" | "urls" | "main") {
        return None;
    }
    Some(candidate)
}

inventory::collect!(ModelEntry);

/// One `#[rustango(generic_m2m(...))]` relation, so a delete of the owner
/// can clear its junction rows. Registered by the derive.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct GenericM2MEntry {
    pub(crate) owner: &'static ModelSchema,
    pub(crate) through: &'static str,
    pub(crate) pk_col: &'static str,
    pub(crate) ct_col: &'static str,
    /// The related model's pk column in the pivot; empty when not declared.
    pub(crate) related_col: &'static str,
    /// The related model's table, when declared.
    pub(crate) to: Option<&'static str>,
    /// `make` creates the pivot.
    pub(crate) auto_create: bool,
}

impl GenericM2MEntry {
    #[must_use]
    pub const fn new(
        owner: &'static ModelSchema,
        through: &'static str,
        pk_col: &'static str,
        ct_col: &'static str,
    ) -> Self {
        Self {
            owner,
            through,
            pk_col,
            ct_col,
            related_col: "",
            to: None,
            auto_create: false,
        }
    }

    /// The related end: its pivot column and, when declared, its table.
    #[must_use]
    pub const fn related(mut self, column: &'static str, to: Option<&'static str>) -> Self {
        self.related_col = column;
        self.to = to;
        self
    }

    /// Whether `make` creates the pivot.
    #[must_use]
    pub const fn auto_create(mut self, on: bool) -> Self {
        self.auto_create = on;
        self
    }
}

inventory::collect!(GenericM2MEntry);

/// Every [`FieldSchema`] field, for the derive to build as a literal.
///
/// Exhaustive on purpose: a new schema field is a compile error in the
/// derive instead of a silent `new()` default.
#[doc(hidden)]
#[allow(clippy::exhaustive_structs)]
#[derive(Debug, Clone, Copy)]
pub struct FieldSchemaParts {
    pub name: &'static str,
    pub column: &'static str,
    pub ty: FieldType,
    pub nullable: bool,
    pub primary_key: bool,
    pub relation: Option<Relation>,
    pub max_length: Option<u32>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub default: Option<&'static str>,
    pub auto: bool,
    pub auto_now: bool,
    pub unique: bool,
    pub generated_as: Option<&'static str>,
    pub help_text: Option<&'static str>,
    pub choices: Option<&'static [(&'static str, &'static str)]>,
    pub db_comment: Option<&'static str>,
    pub verbose_name: Option<&'static str>,
    pub editable: bool,
    pub blank: bool,
    pub case_insensitive: bool,
    pub fk_on_delete: Option<OnDeleteAction>,
    pub validators: &'static [&'static str],
    pub cast: Option<FieldCast>,
    pub secret: Option<bool>,
    pub decimal: Option<DecimalSpec>,
}

impl FieldSchema {
    /// No `..` in the destructure: a field added on either side fails to compile.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_parts(parts: FieldSchemaParts) -> Self {
        let FieldSchemaParts {
            name,
            column,
            ty,
            nullable,
            primary_key,
            relation,
            max_length,
            min,
            max,
            default,
            auto,
            auto_now,
            unique,
            generated_as,
            help_text,
            choices,
            db_comment,
            verbose_name,
            editable,
            blank,
            case_insensitive,
            fk_on_delete,
            validators,
            cast,
            secret,
            decimal,
        } = parts;
        Self {
            name,
            column,
            ty,
            nullable,
            primary_key,
            relation,
            max_length,
            min,
            max,
            default,
            auto,
            auto_now,
            unique,
            generated_as,
            help_text,
            choices,
            db_comment,
            verbose_name,
            editable,
            blank,
            case_insensitive,
            fk_on_delete,
            validators,
            cast,
            secret,
            decimal,
        }
    }
}

/// Every [`ModelSchema`] field, for the derive to build as a literal.
///
/// Exhaustive on purpose: a new schema field is a compile error in the
/// derive instead of a silent `new()` default.
#[doc(hidden)]
#[allow(clippy::exhaustive_structs)]
#[derive(Debug, Clone, Copy)]
pub struct ModelSchemaParts {
    pub name: &'static str,
    pub table: &'static str,
    pub table_schema: Option<&'static str>,
    pub fields: &'static [FieldSchema],
    pub display: Option<&'static str>,
    pub app_label: Option<&'static str>,
    pub admin: Option<&'static AdminConfig>,
    pub soft_delete_column: Option<&'static str>,
    pub permissions: bool,
    pub audit_track: Option<&'static [&'static str]>,
    pub m2m: &'static [M2MRelation],
    pub indexes: &'static [IndexSchema],
    pub check_constraints: &'static [CheckConstraint],
    pub exclusion_constraints: &'static [ExclusionConstraint],
    pub default_permissions: &'static [&'static str],
    pub composite_relations: &'static [CompositeFkRelation],
    pub generic_relations: &'static [GenericRelation],
    pub scope: ModelScope,
    pub default_order: &'static [(&'static str, bool)],
    pub is_view: bool,
    pub verbose_name: Option<&'static str>,
    pub verbose_name_plural: Option<&'static str>,
    pub managed: bool,
    pub db_table_comment: Option<&'static str>,
    pub default_related_name: Option<&'static str>,
    pub base_manager_name: Option<&'static str>,
    pub required_db_vendor: Option<&'static str>,
    pub required_db_features: &'static [&'static str],
    pub order_with_respect_to: Option<&'static str>,
    pub proxy: bool,
    pub get_latest_by: Option<(&'static str, bool)>,
    pub extra_permissions: &'static [(&'static str, &'static str)],
    pub global_scopes: &'static [GlobalScope],
    pub access: Option<TableAccess>,
    pub temporary: bool,
}

impl ModelSchema {
    /// No `..` in the destructure: a field added on either side fails to compile.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_parts(parts: ModelSchemaParts) -> Self {
        let ModelSchemaParts {
            name,
            table,
            table_schema,
            fields,
            display,
            app_label,
            admin,
            soft_delete_column,
            permissions,
            audit_track,
            m2m,
            indexes,
            check_constraints,
            exclusion_constraints,
            default_permissions,
            composite_relations,
            generic_relations,
            scope,
            default_order,
            is_view,
            verbose_name,
            verbose_name_plural,
            managed,
            db_table_comment,
            default_related_name,
            base_manager_name,
            required_db_vendor,
            required_db_features,
            order_with_respect_to,
            proxy,
            get_latest_by,
            extra_permissions,
            global_scopes,
            access,
            temporary,
        } = parts;
        // A temp table is created by its connection, never a view or someone else's.
        assert!(
            !temporary || (!is_view && !proxy && managed),
            "`temporary` cannot be combined with `view`, `proxy` or `managed = false`"
        );
        assert!(
            temporary == is_temp_table_name(table),
            "the `tmp_` table prefix is for `#[rustango(temporary)]` models only, and they need it"
        );
        Self {
            name,
            table,
            table_schema,
            shape: None,
            fields,
            display,
            app_label,
            admin,
            soft_delete_column,
            permissions,
            audit_track,
            m2m,
            indexes,
            check_constraints,
            exclusion_constraints,
            default_permissions,
            composite_relations,
            generic_relations,
            scope,
            default_order,
            is_view,
            verbose_name,
            verbose_name_plural,
            managed,
            db_table_comment,
            default_related_name,
            base_manager_name,
            required_db_vendor,
            required_db_features,
            order_with_respect_to,
            proxy,
            get_latest_by,
            extra_permissions,
            global_scopes,
            access,
            temporary,
        }
    }
}

/// Every [`AdminConfig`] field, for the derive to build as a literal.
///
/// Exhaustive on purpose: a new schema field is a compile error in the
/// derive instead of a silent `new()` default.
#[doc(hidden)]
#[allow(clippy::exhaustive_structs)]
#[derive(Debug, Clone, Copy)]
pub struct AdminConfigParts {
    pub list_display: &'static [&'static str],
    pub search_fields: &'static [&'static str],
    pub list_per_page: usize,
    pub ordering: &'static [(&'static str, bool)],
    pub readonly_fields: &'static [&'static str],
    pub list_filter: &'static [&'static str],
    pub actions: &'static [&'static str],
    pub fieldsets: &'static [Fieldset],
    pub list_display_links: &'static [&'static str],
    pub search_help_text: &'static str,
    pub actions_on_top: bool,
    pub actions_on_bottom: bool,
    pub date_hierarchy: &'static str,
    pub prepopulated_fields: &'static [PrepopulatedField],
    pub raw_id_fields: &'static [&'static str],
    pub autocomplete_fields: &'static [&'static str],
    pub list_select_related: ListSelectRelated,
    pub formfield_overrides: &'static [(&'static str, &'static str)],
}

impl AdminConfig {
    /// No `..` in the destructure: a field added on either side fails to compile.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_parts(parts: AdminConfigParts) -> Self {
        let AdminConfigParts {
            list_display,
            search_fields,
            list_per_page,
            ordering,
            readonly_fields,
            list_filter,
            actions,
            fieldsets,
            list_display_links,
            search_help_text,
            actions_on_top,
            actions_on_bottom,
            date_hierarchy,
            prepopulated_fields,
            raw_id_fields,
            autocomplete_fields,
            list_select_related,
            formfield_overrides,
        } = parts;
        Self {
            list_display,
            search_fields,
            list_per_page,
            ordering,
            readonly_fields,
            list_filter,
            actions,
            fieldsets,
            list_display_links,
            search_help_text,
            actions_on_top,
            actions_on_bottom,
            date_hierarchy,
            prepopulated_fields,
            raw_id_fields,
            autocomplete_fields,
            list_select_related,
            formfield_overrides,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::infer_app_label_from_module_path as infer;
    use super::ModelSchema;

    #[test]
    fn infers_app_from_submodule() {
        assert_eq!(infer("my_app::blog::models"), Some("blog"));
        assert_eq!(infer("my_app::shop::models"), Some("shop"));
        assert_eq!(infer("my_app::auth"), Some("auth"));
    }

    #[test]
    fn returns_none_for_project_root_models() {
        assert_eq!(infer("my_app"), None);
        assert_eq!(infer("my_app::models"), None);
        assert_eq!(infer("my_app::views"), None);
    }

    /// A framework model's label must not follow its module path, or a
    /// module move renames its content type, fixtures and admin group.
    /// Test-only models (in `tests` modules) are out of scope.
    #[test]
    fn every_framework_model_names_its_app() {
        let test_only = |p: &str| p.split("::").any(|s| s == "tests" || s.ends_with("_tests"));
        let missing: Vec<String> = inventory::iter::<super::ModelEntry>
            .into_iter()
            .filter(|e| e.is_framework() && !test_only(e.module_path))
            .filter(|e| e.schema.app_label.is_none())
            .map(|e| format!("{} ({})", e.schema.table, e.module_path))
            .collect();
        assert!(missing.is_empty(), "add `app = \"..\"` to: {missing:#?}");
    }

    #[test]
    fn temp_prefix_is_exact() {
        use super::is_temp_table_name as temp;
        assert!(temp("tmp_x") && temp("tmp_"));
        assert!(!temp("tmp") && !temp("tmpx") && !temp("item_tmp_") && !temp(""));
    }

    #[test]
    fn a_framework_table_is_known_after_any_underscores() {
        use super::is_framework_table as ours;
        assert!(ours("rustango_jobs") && ours("__RUSTANGO_migrations__"));
        assert!(ours("_rustango_rebuild_t"));
        assert!(!ours("rustango") && !ours("__") && !ours("") && !ours("my_rustango_t"));
    }

    #[test]
    #[should_panic(expected = "`tmp_` table prefix")]
    fn a_plain_schema_may_not_take_the_temp_prefix() {
        let table = std::hint::black_box("tmp_real");
        let _ = ModelSchema::new("Real", table);
    }

    /// Rows of a query's answer have no key, so its own order breaks a tie.
    #[test]
    #[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
    fn a_sort_ends_with_the_key_or_the_default_order() {
        use super::FieldSchema;
        use super::FieldType;
        use crate::core::OrderItem;
        let field = |name, pk| {
            let mut f = FieldSchema::new(name, name, FieldType::I64);
            f.primary_key = pk;
            f
        };
        let order = |pk: bool| {
            let mut model = ModelSchema::new("Sold", "sold");
            model.fields = vec![field("id", pk), field("town", false), field("n", false)].leak();
            model.default_order = &[("n", true), ("town", false), ("gone", false)];
            let sorted = model.with_pk_tiebreak(vec![OrderItem::column("town", true)]);
            let names = sorted.iter().map(|o| o.column_name().unwrap());
            names.collect::<Vec<_>>()
        };
        assert_eq!(order(true), ["town", "id"]);
        assert_eq!(order(false), ["town", "n"]);
    }
}
