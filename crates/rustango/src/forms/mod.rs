//! Form parsing, validation, and saving — shared between the auto-admin
//! and user route handlers.
//!
//! ## Three form types
//!
//! | Type | When to use |
//! |---|---|
//! | [`Form`] + `#[derive(Form)]` | Typed struct with declared fields and compile-time validators |
//! | [`ModelForm`] | Any [`Model`](crate::core::Model) table — parse + validate + save without a dedicated struct |
//! | [`DynamicForm`] | Runtime JSON-schema forms (surveys, intake, admin-configurable) |
//!
//! ## `#[derive(Form)]` usage
//!
//! The derive is `rustango::Form`; the trait it implements is
//! [`forms::Form`](Form). A field is optional when its type is `Option<T>`.
//!
//! ```
//! use std::collections::HashMap;
//!
//! use rustango::forms::Form as _;
//!
//! #[derive(rustango::Form)]
//! struct ContactForm {
//!     #[form(max_length = 100)]
//!     name: String,
//!     #[form(max_length = 200)]
//!     email: String,
//!     message: Option<String>,
//! }
//!
//! // In a handler, `data` comes from axum's `Form<HashMap<String, String>>`.
//! let mut data = HashMap::new();
//! data.insert("name".to_owned(), "Ada".to_owned());
//! data.insert("email".to_owned(), "ada@example.com".to_owned());
//! match ContactForm::parse(&data) {
//!     Ok(form) => assert!(form.message.is_none() && form.name == "Ada"),
//!     Err(errors) => panic!("{errors}"),
//! }
//! ```
//!
//! ## `ModelForm` usage
//!
//! ```no_run
//! use std::collections::HashMap;
//!
//! use rustango::core::{Model as _, SqlValue};
//! use rustango::forms::{ModelForm, ModelFormError};
//! use rustango::sql::Pool;
//!
//! #[derive(rustango::Model)]
//! #[rustango(table = "posts")]
//! pub struct Post {
//!     #[rustango(primary_key)]
//!     pub id: rustango::Auto<i64>,
//!     pub title: String,
//! }
//!
//! # async fn demo(pool: Pool, form_data: HashMap<String, String>, post_id: i64) {
//! // Insert
//! let form = ModelForm::new(Post::SCHEMA, form_data.clone());
//! match form.save(&pool).await {
//!     Ok(pk) => println!("created {pk:?}"),
//!     Err(ModelFormError::Validation(errors)) => println!("{errors}"),
//!     Err(ModelFormError::Database(e)) => eprintln!("{e}"),
//!     Err(e) => eprintln!("{e}"),
//! }
//!
//! // Update (provide the existing PK)
//! let pk = SqlValue::I64(post_id);
//! let form = ModelForm::for_update(Post::SCHEMA, form_data, pk);
//! let _ = form.save(&pool).await;
//! # }
//! # fn main() {}
//! ```

use crate::error::body::server_error_body;
use crate::orm::audit;
use crate::query::list_params;
use crate::sql;
use crate::sql::{ExecError, Pool, ReusableExecutor};
use crate::text::dateparse;
use chrono::{NaiveDate, NaiveTime, Utc};
use futures_util::FutureExt as _;
use serde_json::value::RawValue;
use serde_json::{json, Number, Value};
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;

use crate::core::{
    ArrayElem, Assignment, CountQuery, FieldSchema, FieldType, Filter, IndexSchema, InsertQuery,
    Model, ModelSchema, Op, SelectQuery, SqlValue, UpdateQuery, WhereExpr, WriteKind,
};
use crate::text::json::{parse_max, JsonInputError, MAX_JSON_BYTES};

/// Write-body members typed as sent, shared by ViewSet and ModelForm JSON.
pub(crate) mod body;

#[cfg(feature = "csrf")]
pub mod csrf;

/// Form sets — parse N copies of the same [`Form`] from a single
/// HTTP request payload keyed `<prefix>-<N>-<field>`.
pub mod formset;

#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) mod input_value;

/// Reusable declarative field-constraint validators (`max_length` /
/// `min_length` / `min` / `max` / `choices`), shared by the serializer
/// write path. Messages match the admin `DynamicForm`.
pub mod validators;

#[cfg(any(feature = "admin", feature = "_dynmodels"))]
pub(crate) mod words;

// ------------------------------------------------------------------ FormErrors

/// All validation errors collected from a form submission.
///
/// Field errors are keyed by the Rust field name. Non-field errors
/// are for cross-field or business-logic failures not tied to a
/// single input.
#[derive(Debug, Default, thiserror::Error)]
pub struct FormErrors {
    fields: HashMap<String, Vec<String>>,
    non_field: Vec<String>,
}

impl FormErrors {
    /// Add an error for a specific field.
    pub fn add(&mut self, field: impl Into<String>, msg: impl Into<String>) {
        self.fields
            .entry(field.into())
            .or_default()
            .push(msg.into());
    }

    /// The `details` of a `422`: field to its messages, and `non_field_errors`.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn to_details(&self) -> Value {
        let mut map = serde_json::Map::new();
        for (field, msgs) in self.fields() {
            map.insert(field.clone(), json!(msgs));
        }
        if !self.non_field().is_empty() {
            map.insert("non_field_errors".to_owned(), json!(self.non_field()));
        }
        Value::Object(map)
    }

    /// Add an error not tied to any specific field.
    pub fn add_non_field(&mut self, msg: impl Into<String>) {
        self.non_field.push(msg.into());
    }

    /// `true` when there are no errors.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.non_field.is_empty()
    }

    /// Per-field error lists, keyed by field name.
    pub fn fields(&self) -> &HashMap<String, Vec<String>> {
        &self.fields
    }

    /// Non-field error list.
    pub fn non_field(&self) -> &[String] {
        &self.non_field
    }

    /// Drain every entry from `other` into `self`. Used by composable
    /// validation flows that aggregate per-field + cross-field errors
    /// into one collection.
    pub fn merge(&mut self, mut other: FormErrors) {
        for (field, msgs) in other.fields.drain() {
            self.fields.entry(field).or_default().extend(msgs);
        }
        self.non_field.extend(other.non_field.drain(..));
    }

    /// All messages for `field`, or an empty slice.
    pub fn get(&self, field: &str) -> &[String] {
        self.fields.get(field).map(Vec::as_slice).unwrap_or(&[])
    }

    /// First field name with errors, if any. Useful for converting to
    /// single-error representations.
    pub fn first_field(&self) -> Option<&str> {
        self.fields.keys().next().map(String::as_str)
    }
}

impl fmt::Display for FormErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (field, msgs) in &self.fields {
            for msg in msgs {
                writeln!(f, "{field}: {msg}")?;
            }
        }
        for msg in &self.non_field {
            writeln!(f, "__all__: {msg}")?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ Form trait

/// Trait every `#[derive(Form)]` struct implements.
///
/// Parse a string-keyed payload (the shape axum's
/// `Form<HashMap<String, String>>` produces) into the typed struct,
/// collecting **all** field errors before returning.
pub trait Form: Sized {
    /// Parse a form payload. All field errors are collected — the
    /// returned `Err` may describe failures in more than one field.
    ///
    /// # Errors
    /// Returns [`FormErrors`] describing every field that failed
    /// validation.
    fn parse(data: &HashMap<String, String>) -> Result<Self, FormErrors>;
}

// ------------------------------------------------------------------ FormError (legacy single-error)

/// Single-field error type used by the low-level parsers and the admin.
///
/// New code should use [`FormErrors`] (multi-error). This type is kept
/// for the admin's CRUD path which reports one error at a time.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FormError {
    #[error("required field `{field}` was missing from the form")]
    Missing { field: String },

    #[error("field `{field}` has invalid {ty} value `{value}`: {detail}")]
    Parse {
        field: String,
        ty: &'static str,
        value: String,
        detail: String,
    },

    #[error("PK field `{field}` of type {ty} is not supported in URL paths")]
    UnsupportedPk { field: String, ty: &'static str },

    /// The value of a sealed field could not be encrypted; it is never echoed.
    #[error("field `{field}` could not be sealed: {detail}")]
    Seal { field: String, detail: String },
}

impl From<FormError> for FormErrors {
    fn from(e: FormError) -> Self {
        let mut errors = FormErrors::default();
        match &e {
            FormError::Missing { field }
            | FormError::Parse { field, .. }
            | FormError::Seal { field, .. } => {
                errors.add(field.clone(), e.to_string());
            }
            FormError::UnsupportedPk { field, .. } => {
                errors.add(field.clone(), e.to_string());
            }
        }
        errors
    }
}

// ------------------------------------------------------------------ low-level parsers (admin + ModelForm)

/// Whether a browser drops `key` from a path, escaped or not, so the pages
/// of a row with that key could never be opened.
pub(crate) fn is_unreachable_key(key: &str) -> bool {
    matches!(key, "." | "..")
}

/// `value` for `field` of a new row; refused as a key no page could show.
pub(crate) fn new_row_value(field: &FieldSchema, value: SqlValue) -> Result<SqlValue, FormError> {
    match &value {
        SqlValue::String(key) if field.primary_key && is_unreachable_key(key) => {
            Err(FormError::Parse {
                field: field.name.to_owned(),
                ty: "key",
                value: key.clone(),
                detail: "a key cannot be `.` or `..`: no page could show the row".to_owned(),
            })
        }
        _ => Ok(value),
    }
}

/// Parse a single PK fragment from a URL path segment into an `SqlValue`.
///
/// # Errors
/// [`FormError::Parse`] when the string doesn't match the field's type.
/// [`FormError::UnsupportedPk`] when the field type can't sit in a URL path.
pub fn parse_pk_string(field: &FieldSchema, raw: &str) -> Result<SqlValue, FormError> {
    let make_parse_err = |ty: &'static str, e: &dyn fmt::Display| FormError::Parse {
        field: field.name.to_owned(),
        ty,
        value: raw.to_owned(),
        detail: e.to_string(),
    };
    match field.ty {
        FieldType::I16 => raw
            .parse::<i16>()
            .map(SqlValue::I16)
            .map_err(|e| make_parse_err("i16", &e)),
        FieldType::I32 => raw
            .parse::<i32>()
            .map(SqlValue::I32)
            .map_err(|e| make_parse_err("i32", &e)),
        FieldType::I64 => raw
            .parse::<i64>()
            .map(SqlValue::I64)
            .map_err(|e| make_parse_err("i64", &e)),
        // Postgres refuses NUL in text: no key may carry one to a query.
        FieldType::String => list_params::reject_nul(raw)
            .map(|k| SqlValue::String(k.to_owned()))
            .map_err(|e| make_parse_err("String", &e)),
        FieldType::Uuid => uuid::Uuid::parse_str(raw)
            .map(SqlValue::Uuid)
            .map_err(|e| make_parse_err("Uuid", &e)),
        FieldType::Bool
        | FieldType::F32
        | FieldType::F64
        | FieldType::DateTime
        | FieldType::Date
        | FieldType::Time
        | FieldType::Json
        | FieldType::Decimal
        | FieldType::Binary
        // Array / range / hstore /
        // vector / geometry can't be a PK.
        | FieldType::Array(_)
        | FieldType::Range(_)
        | FieldType::HStore
        | FieldType::Vector(_)
        | FieldType::Geometry(_) => Err(FormError::UnsupportedPk {
            field: field.name.to_owned(),
            ty: field.ty.as_str(),
        }),
    }
}

/// Whether leaving `field` out of a full write is a [`FormError::Missing`].
/// The OpenAPI request schemas mark these `required`, less
/// [`absent_takes_default`] ones on create.
pub(crate) fn absent_is_missing(field: &FieldSchema) -> bool {
    !field.nullable && !matches!(field.ty, FieldType::Bool)
}

/// How a write body was encoded; it decides what an absent Bool means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Encoding {
    Json,
    /// An HTML form: an absent Bool is an unticked box.
    Form,
}

/// A non-PK field an INSERT leaves to its column `DEFAULT` when the body
/// omits it. A PK must be sent: MySQL cannot read a defaulted one back.
pub(crate) fn absent_takes_default(field: &FieldSchema, encoding: Encoding) -> bool {
    field.default.is_some()
        && !field.primary_key
        && (encoding == Encoding::Json || field.ty != FieldType::Bool)
}

#[cfg(feature = "admin")]
/// A form create leaves `field` to its column `DEFAULT`: it was not sent,
/// or sent blank where blank is no valid value (a NOT NULL non-text field).
pub(crate) fn blank_takes_default(field: &FieldSchema, raw: Option<&str>) -> bool {
    absent_takes_default(field, Encoding::Form)
        && raw.is_none_or(|v| v.is_empty() && !field.nullable && field.ty != FieldType::String)
}

#[cfg(feature = "admin")]
/// A literal column default as a form value: a number, or a quoted
/// string. `None` for an expression such as `CURRENT_TIMESTAMP`.
pub(crate) fn default_form_value(field: &FieldSchema) -> Option<String> {
    let d = field.default?.trim();
    match field.ty {
        FieldType::I16 | FieldType::I32 | FieldType::I64 => {
            d.parse::<i64>().ok().map(|n| n.to_string())
        }
        FieldType::F32 | FieldType::F64 | FieldType::Decimal => {
            d.parse::<f64>().ok().map(|_| d.to_owned())
        }
        FieldType::String => {
            let inner = d.strip_prefix('\'')?.strip_suffix('\'')?;
            // A lone quote inside means it is no single literal.
            (!inner.replace("''", "").contains('\'')).then(|| inner.replace("''", "'"))
        }
        _ => None,
    }
}

/// Parse one form value from a raw string.
///
/// Empty string + nullable field → `SqlValue::Null`.
/// Empty string + required String field → `FormError::Missing`, or `""` when it is `blank`.
/// An absent key is `false` for a NOT NULL Bool (unchecked checkbox)
/// and `NULL` for a nullable one. A Bool accepts `true/false/1/0/on/off/yes/no`
/// (any case) or empty; anything else is a [`FormError::Parse`].
///
/// # Errors
/// As [`parse_pk_string`], plus [`FormError::Missing`].
pub fn parse_form_value(field: &FieldSchema, raw: Option<&str>) -> Result<SqlValue, FormError> {
    parse_body_value(field, raw, Encoding::Form)
}

/// [`parse_form_value`] for a body of `encoding`. JSON spells NULL as
/// `null`, so there an empty string on a String field stays `""`.
/// A sealed field comes back sealed, as the ORM writes it: every writer parses here.
pub(crate) fn parse_body_value(
    field: &FieldSchema,
    raw: Option<&str>,
    encoding: Encoding,
) -> Result<SqlValue, FormError> {
    seal_input(field, parse_plain(field, raw, encoding)?)
}

/// `value` sealed when `field` is a sealed cast (`Cast<EncryptedString>`).
#[cfg(feature = "casts")]
fn seal_input(field: &FieldSchema, value: SqlValue) -> Result<SqlValue, FormError> {
    match value {
        SqlValue::String(plain) if field.cast == Some(crate::core::FieldCast::Sealed) => {
            crate::orm::casts::encrypt(plain.as_bytes())
                .map(SqlValue::String)
                .map_err(|e| FormError::Seal {
                    field: field.name.to_owned(),
                    detail: e.to_string(),
                })
        }
        other => Ok(other),
    }
}

/// Without `casts` no model field is sealed.
#[cfg(not(feature = "casts"))]
fn seal_input(_: &FieldSchema, value: SqlValue) -> Result<SqlValue, FormError> {
    Ok(value)
}

fn parse_plain(
    field: &FieldSchema,
    raw: Option<&str>,
    encoding: Encoding,
) -> Result<SqlValue, FormError> {
    let Some(raw) = raw else {
        if absent_is_missing(field) {
            return Err(FormError::Missing {
                field: field.name.to_owned(),
            });
        }
        return Ok(if field.nullable {
            SqlValue::Null
        } else {
            SqlValue::Bool(false)
        });
    };
    if field.nullable
        && raw.is_empty()
        && !(encoding == Encoding::Json && field.ty == FieldType::String)
    {
        return Ok(SqlValue::Null);
    }
    // An empty NOT NULL String is missing unless the field is `blank`.
    if matches!(field.ty, FieldType::String) && !field.nullable && !field.blank && raw.is_empty() {
        return Err(FormError::Missing {
            field: field.name.to_owned(),
        });
    }
    let make_parse_err = |ty: &'static str, e: &dyn fmt::Display| FormError::Parse {
        field: field.name.to_owned(),
        ty,
        value: raw.to_owned(),
        detail: e.to_string(),
    };
    match field.ty {
        // Strict: junk such as `nope` is an error, not `true`.
        FieldType::Bool => checkbox(raw)
            .map(SqlValue::Bool)
            .ok_or_else(|| make_parse_err("bool", &"expected true or false")),
        FieldType::I16 => raw
            .parse::<i16>()
            .map(SqlValue::I16)
            .map_err(|e| make_parse_err("i16", &e)),
        FieldType::I32 => raw
            .parse::<i32>()
            .map(SqlValue::I32)
            .map_err(|e| make_parse_err("i32", &e)),
        FieldType::I64 => raw
            .parse::<i64>()
            .map(SqlValue::I64)
            .map_err(|e| make_parse_err("i64", &e)),
        // NaN and inf pass every bound, and no backend stores them as sent.
        FieldType::F32 => match raw.parse::<f32>() {
            Ok(n) if n.is_finite() => Ok(SqlValue::F32(n)),
            Ok(_) => Err(make_parse_err("f32", &"not a finite number")),
            Err(e) => Err(make_parse_err("f32", &e)),
        },
        FieldType::F64 => match raw.parse::<f64>() {
            Ok(n) if n.is_finite() => Ok(SqlValue::F64(n)),
            Ok(_) => Err(make_parse_err("f64", &"not a finite number")),
            Err(e) => Err(make_parse_err("f64", &e)),
        },
        FieldType::String => Ok(SqlValue::String(raw.to_owned())),
        FieldType::Uuid => uuid::Uuid::parse_str(raw)
            .map(SqlValue::Uuid)
            .map_err(|e| make_parse_err("Uuid", &e)),
        FieldType::Date => NaiveDate::parse_from_str(raw, "%Y-%m-%d")
            .map(SqlValue::Date)
            .map_err(|e| make_parse_err("Date", &e)),
        FieldType::DateTime => dateparse::form_datetime(raw)
            .map(SqlValue::DateTime)
            .map_err(|e| make_parse_err("DateTime", &e)),
        FieldType::Json => {
            if raw.is_empty() {
                Ok(SqlValue::Json(json!({})))
            } else {
                json_text(raw)
                    .map_err(|e| make_parse_err("Json", &e))?
                    .map(SqlValue::Json)
                    .map_err(|e| make_parse_err("Json", &e))
            }
        }
        // `123.45` / `-0.001`, or `1e3` as a JSON number may spell it;
        // anything else is refused rather than truncated.
        FieldType::Decimal => raw
            .parse::<rust_decimal::Decimal>()
            .or_else(|e| {
                if raw.contains(['e', 'E']) {
                    rust_decimal::Decimal::from_scientific(raw)
                } else {
                    Err(e)
                }
            })
            .map(SqlValue::Decimal)
            .map_err(|e| make_parse_err("Decimal", &e)),
        // Binary form input is uncommon; accept lowercase hex (no
        // separator, even-length) and reject anything else. File
        // uploads / base64 / multipart are a separate code path.
        FieldType::Binary => {
            if raw.len() % 2 != 0 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(make_parse_err(
                    "Binary",
                    &"expected lowercase hex (even length)",
                ));
            }
            let bytes = raw
                .as_bytes()
                .chunks_exact(2)
                .map(|c| {
                    let h = (c[0] as char).to_digit(16).unwrap_or(0) as u8;
                    let l = (c[1] as char).to_digit(16).unwrap_or(0) as u8;
                    (h << 4) | l
                })
                .collect::<Vec<u8>>();
            Ok(SqlValue::Binary(bytes))
        }
        // A time input may post milliseconds; a stored value has micros.
        FieldType::Time => NaiveTime::parse_from_str(raw, "%H:%M:%S%.f")
            .or_else(|_| NaiveTime::parse_from_str(raw, "%H:%M"))
            .map(SqlValue::Time)
            .map_err(|e| make_parse_err("Time", &e)),
        // PG array column from a form field: comma-separated
        // input (`a, b, c`). Empty / whitespace-only input → empty array.
        // A JSON array (a REST body) is read as one, so items keep commas; a
        // `null` item is refused, and so is a non-string one for text in JSON.
        FieldType::Array(elem) => {
            let json = json_text(raw.trim()).map_err(|e| make_parse_err("array", &e))?;
            let parts: Vec<String> = match json {
                Ok(Value::Array(items)) => items
                    .into_iter()
                    .map(|v| match v {
                        Value::String(s) => Ok(s),
                        other
                            if other.is_null()
                                || (encoding == Encoding::Json && elem == ArrayElem::Text) =>
                        {
                            Err(make_parse_err(
                                "array",
                                &format!("`{other}` does not fit an item"),
                            ))
                        }
                        other => Ok(other.to_string()),
                    })
                    .collect::<Result<_, _>>()?,
                _ if raw.trim().is_empty() => Vec::new(),
                _ => raw.split(',').map(|p| p.trim().to_owned()).collect(),
            };
            match elem {
                ArrayElem::Text => Ok(SqlValue::Array(
                    parts.into_iter().map(SqlValue::String).collect(),
                )),
                ArrayElem::Int => parts
                    .into_iter()
                    .map(|s| s.parse::<i32>().map(SqlValue::I32))
                    .collect::<Result<Vec<_>, _>>()
                    .map(SqlValue::Array)
                    .map_err(|e| make_parse_err("array<i32>", &e)),
                ArrayElem::BigInt => parts
                    .into_iter()
                    .map(|s| s.parse::<i64>().map(SqlValue::I64))
                    .collect::<Result<Vec<_>, _>>()
                    .map(SqlValue::Array)
                    .map_err(|e| make_parse_err("array<i64>", &e)),
            }
        }
        // PG range column from a form field: the raw input is a
        // range literal (`[1,10)`), bound as-is and implicit-cast by PG.
        FieldType::Range(_) => Ok(SqlValue::RangeLiteral(raw.to_owned())),
        // PG hstore column from a form field: a JSON object
        // (`{"k":"v"}`, null values allowed) parsed into key→value pairs.
        FieldType::HStore => {
            let map: std::collections::BTreeMap<String, Option<String>> = json_text(raw)
                .map_err(|e| make_parse_err("hstore (JSON object)", &e))?
                .and_then(|v| Ok(serde_json::from_value(v)?))
                .map_err(|e| make_parse_err("hstore (JSON object)", &e))?;
            Ok(SqlValue::HStore(map.into_iter().collect()))
        }
        // Pgvector column from a form field: a JSON array of
        // numbers (`[0.1, 0.2, 0.3]`).
        FieldType::Vector(_) => {
            let vec: Vec<f32> = parse_max(raw, MAX_JSON_BYTES)
                .map_err(|e| make_parse_err("vector (JSON array of numbers)", &e))?;
            Ok(SqlValue::Vector(vec))
        }
        // PostGIS geometry from a form field: a JSON Point object
        // (`{"x": 1.5, "y": -2.25, "srid": 4326}`; `srid` defaults to 4326).
        FieldType::Geometry(_) => {
            let p: crate::sql::Point = parse_max(raw, 4096)
                .map_err(|e| make_parse_err("geometry (JSON {x, y, srid?})", &e))?;
            Ok(p.into())
        }
    }
}

/// `raw` as JSON: the outer error is a NUL in any key or string, which no
/// caller may store (Postgres refuses it); the inner one is text that is not JSON.
fn json_text(
    raw: &str,
) -> Result<Result<Value, JsonInputError>, crate::query::list_params::NulInValue> {
    match parse_max::<Value>(raw, MAX_JSON_BYTES) {
        Ok(v) => list_params::reject_nul_json(&v).map(|()| Ok(v)),
        Err(e) => Ok(Err(e)),
    }
}

/// Walk every scalar field of `model` and turn the form payload into
/// a `(column, value)` list ready to feed an `InsertQuery` /
/// `UpdateQuery`. `skip` is a list of field names to omit.
///
/// # Errors
/// As [`parse_form_value`].
pub fn collect_values(
    model: &'static ModelSchema,
    form: &HashMap<String, String>,
    skip: &[&str],
) -> Result<Vec<(&'static str, SqlValue)>, FormError> {
    collect_values_with(model, skip, |field| {
        parse_form_value(field, form.get(field.name).map(String::as_str))
    })
}

/// [`collect_values`] with each field's value from `read`.
pub(crate) fn collect_values_with(
    model: &'static ModelSchema,
    skip: &[&str],
    mut read: impl FnMut(&FieldSchema) -> Result<SqlValue, FormError>,
) -> Result<Vec<(&'static str, SqlValue)>, FormError> {
    let mut out = Vec::new();
    for field in model.scalar_fields() {
        // Server-assigned columns (`Auto<T>` PK with BIGSERIAL,
        // `auto_now_add` / `auto_now` mixins, `auto_uuid`) are never
        // present in HTML forms. Filtering them here keeps both code
        // paths in lock-step. See cookbook chapter 7
        // `modelform_parses_form_encoded_into_typed_values` for the
        // ModelFormFor analogue.
        //
        // Dropping them is right for an UPDATE. For an INSERT, use
        // [`collect_insert_values`] — the timestamps among them have to
        // be supplied rather than left to the column default.
        // A generated column is computed by the database; writing it fails.
        if field.auto || field.generated_as.is_some() || skip.contains(&field.name) {
            continue;
        }
        out.push((field.column, read(field)?));
    }
    Ok(out)
}

/// [`collect_values`], plus the server-assigned timestamps an INSERT
/// has to supply itself.
///
/// `auto_now_add` / `auto_now` columns are absent from every client
/// payload, so a schema-driven writer omits them and the column default
/// fires. That default cannot be trusted: on a SQLite database created
/// before 0.57.5 it can still be `CURRENT_TIMESTAMP`, and `ALTER TABLE`
/// there has no statement that can replace it. Its
/// `YYYY-MM-DD HH:MM:SS` sorts below the canonical spelling, so a
/// cursor keyed on such a column matches every row and serves page one
/// forever.
///
/// Separate from [`collect_values`] rather than a flag on it because
/// the two differ on UPDATE: `auto_now` is restamped there and
/// `auto_now_add` must not be. UPDATE keeps the plain version plus
/// `stamp_auto_now`.
///
/// # Errors
/// As [`collect_values`].
pub fn collect_insert_values(
    model: &'static ModelSchema,
    form: &HashMap<String, String>,
    skip: &[&str],
) -> Result<Vec<(&'static str, SqlValue)>, FormError> {
    collect_insert_values_with(model, skip, |field| {
        parse_form_value(field, form.get(field.name).map(String::as_str))
    })
}

/// [`collect_insert_values`] with each field's value from `read`.
pub(crate) fn collect_insert_values_with(
    model: &'static ModelSchema,
    skip: &[&str],
    mut read: impl FnMut(&FieldSchema) -> Result<SqlValue, FormError>,
) -> Result<Vec<(&'static str, SqlValue)>, FormError> {
    let mut out = collect_values_with(model, skip, |f| read(f).and_then(|v| new_row_value(f, v)))?;
    let now = Utc::now();
    for field in model.scalar_fields() {
        // `skip` drops form input; a server-filled value is stamped even when skipped.
        if out.iter().any(|(c, _)| *c == field.column) {
            continue;
        }
        if let Some(v) = field.insert_stamp(now) {
            out.push((field.column, v));
        }
    }
    Ok(out)
}

/// Add the server-assigned timestamps to a schema-driven INSERT's
/// column list — the `(columns, values)` form, for the writers that
/// build those directly rather than through [`collect_insert_values`].
///
/// **INSERT only.** `auto_now_add` is immutable after insert; an
/// UPDATE uses `stamp_auto_now` instead.
///
/// Idempotent — a column already in the list is left as the caller set
/// it, so an explicit value always wins.
///
/// See [`collect_insert_values`] for why the database default is not
/// good enough.
pub fn stamp_auto_timestamps(
    model: &'static ModelSchema,
    columns: &mut Vec<&'static str>,
    values: &mut Vec<SqlValue>,
) {
    model.stamp_insert(columns, values);
}

/// Restamp every `auto_now` column an UPDATE's `set` list does not
/// already carry; `auto_now_add` is left alone.
pub(crate) fn stamp_auto_now(model: &'static ModelSchema, set: &mut Vec<(&'static str, SqlValue)>) {
    let now = Utc::now();
    for f in model.scalar_fields() {
        if f.auto_now && !set.iter().any(|(c, _)| *c == f.column) {
            set.push((f.column, SqlValue::DateTime(now)));
        }
    }
}

// ------------------------------------------------------------------ ModelForm

/// Error returned by [`ModelForm::save`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ModelFormError {
    #[error("form validation failed:\n{0}")]
    Validation(FormErrors),
    /// Display is opaque, so `to_string()` is safe to show a client; the
    /// driver error is the `source()`, for logs.
    #[error("database error")]
    Database(#[from] ExecError),
}
crate::sql::retry_error!(ModelFormError, [Database]);

/// Schema-driven form that can insert or update any
/// [`Model`](crate::core::Model) row.
///
/// `ModelForm` reads the model's [`ModelSchema`] to know which fields
/// to parse and validate — no separate struct required.
///
/// ## Insert
///
/// ```ignore
/// let form = ModelForm::new(Post::SCHEMA, form_data);
/// match form.save(&pool).await {
///     Ok(pk) => { /* redirect to /__admin/post/{pk} */ }
///     Err(ModelFormError::Validation(errors)) => { /* render errors */ }
///     Err(ModelFormError::Database(e)) => { /* 500 */ }
/// }
/// ```
///
/// ## Update
///
/// ```ignore
/// let pk = SqlValue::I64(post_id);
/// let form = ModelForm::for_update(Post::SCHEMA, form_data, pk);
/// form.save(&pool).await?;
/// ```
pub struct ModelForm {
    schema: &'static ModelSchema,
    data: HashMap<String, String>,
    pk_value: Option<SqlValue>,
    include_fields: Option<Vec<String>>,
    exclude_fields: Vec<String>,
    /// Superuser-only fields this form's user may not write.
    locked: Vec<&'static str>,
}

/// The superuser-only fields a form locks until `acting_superuser(true)`.
#[cfg(feature = "admin")]
fn default_locks(schema: &'static ModelSchema, update: bool) -> Vec<&'static str> {
    use crate::auth::object_permissions::{superuser_fields, AdminWrite};
    let action = if update {
        AdminWrite::Change
    } else {
        AdminWrite::Add
    };
    superuser_fields(schema.table, action)
}

#[cfg(not(feature = "admin"))]
fn default_locks(_schema: &'static ModelSchema, _update: bool) -> Vec<&'static str> {
    Vec::new()
}

/// Take the `locked` fields out of `pairs`; on a new row a locked NOT NULL
/// flag stores `false`.
fn lock_pairs(
    schema: &'static ModelSchema,
    locked: &[&'static str],
    update: bool,
    pairs: &mut Vec<(&'static str, SqlValue)>,
) {
    if locked.is_empty() {
        return;
    }
    pairs.retain(|(column, _)| {
        !schema
            .scalar_fields()
            .any(|f| f.column == *column && locked.contains(&f.name))
    });
    #[cfg(feature = "admin")]
    if !update {
        crate::auth::object_permissions::default_locked_flags(schema, locked, pairs);
    }
    #[cfg(not(feature = "admin"))]
    let _ = update;
}

impl ModelForm {
    /// Create a form for **inserting** a new row.
    pub fn new(schema: &'static ModelSchema, data: HashMap<String, String>) -> Self {
        Self {
            schema,
            data,
            pk_value: None,
            include_fields: None,
            exclude_fields: Vec::new(),
            locked: default_locks(schema, false),
        }
    }

    /// Create a form for **updating** the row identified by `pk`.
    pub fn for_update(
        schema: &'static ModelSchema,
        data: HashMap<String, String>,
        pk: SqlValue,
    ) -> Self {
        Self {
            schema,
            data,
            pk_value: Some(pk),
            include_fields: None,
            exclude_fields: Vec::new(),
            locked: default_locks(schema, true),
        }
    }

    /// Restrict the form to only the named fields. By default all
    /// non-PK, non-auto scalar fields are included. Naming an
    /// `editable = false` field makes `validate` refuse the form.
    pub fn fields(mut self, fields: &[&str]) -> Self {
        self.include_fields = Some(fields.iter().map(|&s| s.to_owned()).collect());
        self
    }

    /// Drop the named fields from the form.
    /// Applied AFTER `fields(...)` if both
    /// are set, so `.fields(&["a", "b", "c"]).exclude(&["b"])`
    /// produces `["a", "c"]`. Excluding a field also drops it from
    /// validation / INSERT / UPDATE. `auto` and generated fields are always
    /// excluded, and so is the PK on update.
    pub fn exclude(mut self, fields: &[&str]) -> Self {
        for f in fields {
            self.exclude_fields.push((*f).to_owned());
        }
        self
    }

    /// The admin's superuser-only fields (`register_admin_superuser_fields!`)
    /// are locked by default: the form leaves them out and a locked NOT NULL
    /// flag stores `false`. `acting_superuser(true)` unlocks them.
    #[cfg(feature = "admin")]
    #[must_use]
    pub fn acting_superuser(mut self, is_superuser: bool) -> Self {
        self.locked = if is_superuser {
            Vec::new()
        } else {
            default_locks(self.schema, self.pk_value.is_some())
        };
        self
    }

    fn should_include(&self, field: &FieldSchema) -> bool {
        let kind = if self.pk_value.is_some() {
            WriteKind::Update
        } else {
            WriteKind::Insert
        };
        if !self.schema.takes_input(field, kind) {
            return false;
        }
        if self.exclude_fields.iter().any(|n| n == field.name) || self.locked.contains(&field.name)
        {
            return false;
        }
        // An omitted defaulted field takes the column default.
        if kind == WriteKind::Insert
            && absent_takes_default(field, Encoding::Form)
            && !self.data.contains_key(field.name)
        {
            return false;
        }
        match &self.include_fields {
            Some(list) => list.iter().any(|n| n == field.name),
            None => true,
        }
    }

    /// Test-only accessor returning the field NAMES the form
    /// currently includes (after applying `fields(...)` /
    /// `exclude(...)` and `FieldSchema::accepts_input`). Useful for asserting
    /// the builder semantics without driving a full validate/save.
    #[cfg(test)]
    pub(crate) fn included_field_names(&self) -> Vec<&'static str> {
        self.schema
            .scalar_fields()
            .filter(|f| self.should_include(f))
            .map(|f| f.name)
            .collect()
    }

    /// Validate form data against the schema. Returns all errors.
    pub fn validate(&self) -> FormErrors {
        let mut errors = FormErrors::default();
        // Naming a field the form never writes is a mistake, not a no-op.
        let named = |f: &&FieldSchema| {
            self.include_fields
                .as_ref()
                .is_some_and(|l| l.iter().any(|n| n == f.name))
        };
        for field in self.schema.scalar_fields().filter(named) {
            let why = if !field.editable {
                "`editable = false`"
            } else if self.schema.soft_delete_column == Some(field.column) {
                "the soft-delete column"
            } else {
                continue;
            };
            errors.add(
                field.name,
                format!(
                    "`{}` is {why}, so a form never writes it: remove it from `.fields([...])`",
                    field.name
                ),
            );
        }
        for field in self.schema.scalar_fields() {
            if !self.should_include(field) {
                continue;
            }
            let raw = self.data.get(field.name).map(String::as_str);
            // The write re-checks these; a form reports them per field.
            let checked = parse_form_value(field, raw)
                .and_then(|v| match self.pk_value {
                    Some(_) => Ok(v),
                    None => new_row_value(field, v),
                })
                .map_err(|e| e.to_string())
                .and_then(|v| {
                    crate::core::validate_value(self.schema.name, field, &v)
                        .map_err(|e| e.to_string())
                });
            if let Err(e) = checked {
                errors.add(field.name, e);
            }
        }
        errors
    }

    /// `true` when all fields pass validation.
    pub fn is_valid(&self) -> bool {
        self.validate().is_empty()
    }

    /// All validation errors. Equivalent to calling `validate()`.
    pub fn errors(&self) -> FormErrors {
        self.validate()
    }

    /// Validate and execute the INSERT or UPDATE. Returns the PK value
    /// (newly generated for inserts; the supplied value for updates).
    ///
    /// Tri-dialect. Writes on audited models write their audit row in the
    /// same transaction.
    ///
    /// # Errors
    /// [`ModelFormError::Validation`] if any field is invalid.
    /// [`ModelFormError::Database`] for driver-level failures, and with
    /// `is_not_found()` when the row to update is gone.
    pub async fn save(&self, pool: &Pool) -> Result<SqlValue, ModelFormError> {
        self.prepare_save()?.commit(pool).await
    }

    /// Validate without writing. Checks
    /// every included field and returns a mutable
    /// [`PreparedSave`] holding the parsed columns + values, without
    /// touching the DB. The caller can `.set(column, value)` to add
    /// fields the form didn't have (e.g. `author_id` derived from the
    /// session) or override parsed values, then call
    /// [`PreparedSave::commit`] to actually run the
    /// INSERT or UPDATE.
    ///
    /// ```ignore
    /// let mut prep = form.prepare_save()?;
    /// prep.set("author_id", SqlValue::I64(request_user_id));
    /// let pk = prep.commit(&pool).await?;
    /// ```
    ///
    /// # Errors
    /// [`ModelFormError::Validation`] if any field is invalid.
    /// [`ModelFormError::Database`] if the model has no primary key.
    pub fn prepare_save(&self) -> Result<PreparedSave, ModelFormError> {
        let errors = self.validate();
        if !errors.is_empty() {
            return Err(ModelFormError::Validation(errors));
        }

        let pk_field = self.schema.primary_key().ok_or_else(|| {
            ModelFormError::Database(ExecError::Driver(sqlx::Error::Protocol(
                "model has no primary key".into(),
            )))
        })?;

        let mut pairs: Vec<(&'static str, SqlValue)> = Vec::new();
        for field in self.schema.scalar_fields() {
            if !self.should_include(field) {
                continue;
            }
            let raw = self.data.get(field.name).map(String::as_str);
            if let Ok(v) = parse_form_value(field, raw) {
                pairs.push((field.column, v));
            }
        }
        let update = self.pk_value.is_some();
        lock_pairs(self.schema, &self.locked, update, &mut pairs);
        let (columns, values) = pairs.into_iter().unzip();

        Ok(PreparedSave {
            schema: self.schema,
            pk_field,
            pk_value: self.pk_value.clone(),
            columns,
            values,
        })
    }
}

/// Result of `form.prepare_save()`. Holds the validated columns +
/// values ready to INSERT or UPDATE; the caller can mutate before
/// [`Self::commit`] to add session-derived fields the form
/// didn't expose.
///
/// There is no deferred M2M apply yet, because `ModelForm` does not
/// surface M2M form fields. When it does, that lands here.
#[derive(Debug, Clone)]
pub struct PreparedSave {
    schema: &'static ModelSchema,
    pk_field: &'static FieldSchema,
    /// `Some` for UPDATEs (carried over from `ModelForm::pk_value`),
    /// `None` for INSERTs.
    pk_value: Option<SqlValue>,
    /// Columns about to be written, parallel to `values`. Mutable
    /// via [`Self::set`] / [`Self::unset`].
    columns: Vec<&'static str>,
    /// Parsed values for each column, parallel to `columns`.
    values: Vec<SqlValue>,
}

impl PreparedSave {
    /// Add a column / value pair, or replace it if one already
    /// exists for that name. Column lookup is by `FieldSchema.name`
    /// (the Rust field ident, not the SQL column) so callers can use
    /// the same names they wrote in the model definition. Returns
    /// `&mut Self` for chaining.
    ///
    /// Use this when the form omits a field that the DB needs (e.g.
    /// `author_id` derived from the request user) or to override a
    /// parsed value before commit.
    ///
    /// Unknown field names are a no-op — callers that care can
    /// inspect [`Self::has`] first.
    pub fn set(&mut self, field: &str, value: impl Into<SqlValue>) -> &mut Self {
        let Some(target_col) = self
            .schema
            .scalar_fields()
            .find(|f| f.name == field)
            .map(|f| f.column)
        else {
            return self;
        };
        if let Some(idx) = self.columns.iter().position(|c| *c == target_col) {
            self.values[idx] = value.into();
        } else {
            self.columns.push(target_col);
            self.values.push(value.into());
        }
        self
    }

    /// Drop a column from the prepared write, between
    /// `prepare_save()` and the commit.
    /// Unknown field names are a no-op.
    pub fn unset(&mut self, field: &str) -> &mut Self {
        let Some(target_col) = self
            .schema
            .scalar_fields()
            .find(|f| f.name == field)
            .map(|f| f.column)
        else {
            return self;
        };
        if let Some(idx) = self.columns.iter().position(|c| *c == target_col) {
            self.columns.remove(idx);
            self.values.remove(idx);
        }
        self
    }

    /// `true` when the named field is currently in the prepared
    /// write set. Useful for caller-side branching before
    /// [`Self::commit`].
    #[must_use]
    pub fn has(&self, field: &str) -> bool {
        self.schema
            .scalar_fields()
            .find(|f| f.name == field)
            .is_some_and(|f| self.columns.iter().any(|c| *c == f.column))
    }

    /// `true` when this prepared save will INSERT, `false` when it
    /// will UPDATE an existing row. Mirrors the form-side `pk_value`
    /// discriminant.
    #[must_use]
    pub fn is_insert(&self) -> bool {
        self.pk_value.is_none()
    }

    /// Execute the actual INSERT or UPDATE. Same return shape as
    /// [`ModelForm::save`] — the new PK on INSERT, the supplied PK
    /// on UPDATE.
    ///
    /// # Errors
    /// [`ModelFormError::Database`] for driver-level failures, and with
    /// `is_not_found()` when the row to update is gone.
    pub async fn commit(self, pool: &Pool) -> Result<SqlValue, ModelFormError> {
        if let Some(pk_val) = self.pk_value {
            let mut set: Vec<(&'static str, SqlValue)> =
                self.columns.into_iter().zip(self.values).collect();
            stamp_auto_now(self.schema, &mut set);
            let assignments: Vec<Assignment> = set
                .into_iter()
                .map(|(column, val)| Assignment {
                    column,
                    value: val.into(),
                })
                .collect();
            let query = UpdateQuery {
                model: self.schema,
                set: assignments,
                where_clause: WhereExpr::Predicate(Filter {
                    column: self.pk_field.column,
                    op: Op::Eq,
                    value: pk_val.clone(),
                }),
                table_lock_wait: None,
            };
            if audit::update(pool, &query).await? == 0 {
                return Err(crate::orm::shortcuts::not_found().into());
            }
            return Ok(pk_val);
        }

        // INSERT, not UPDATE — so the server-assigned timestamps are
        // stamped here. `should_include` drops every `auto`
        // field, which is right for the payload and wrong for the
        // statement: nothing else supplies them and the column default
        // cannot be trusted. The UPDATE branch above restamps only
        // `auto_now` — `auto_now_add` is immutable after insert.
        let mut columns = self.columns;
        let mut values = self.values;
        stamp_auto_timestamps(self.schema, &mut columns, &mut values);
        let query = InsertQuery {
            model: self.schema,
            columns,
            values,
            returning: vec![self.pk_field.column],
            on_conflict: None,
            generated: vec![],
            table_lock_wait: None,
        };
        // Audited models write their `create` row in the insert's transaction.
        Ok(audit::insert(pool, &query, self.pk_field).await?)
    }
}

// ------------------------------------------------------------------ DynamicForm

/// Field types supported in a [`DynamicForm`] schema.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynamicFieldType {
    Text,
    Textarea,
    Integer,
    Float,
    Boolean,
    Date,
    Datetime,
    Email,
    Url,
    Select,
    MultiSelect,
}

/// One field descriptor in a [`DynamicForm`].
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(from = "DynamicFieldRepr")]
pub struct DynamicField {
    /// Field name — used as the form input name and the cleaned-data key.
    pub name: String,
    /// Human-readable label shown next to the input.
    pub label: String,
    pub field_type: DynamicFieldType,
    /// Defaults to `true` in a JSON schema, except `boolean`: an unticked
    /// box is a valid answer unless the schema says `"required": true`.
    pub required: bool,
    pub max_length: Option<usize>,
    pub min_length: Option<usize>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// `[(value, display_label)]` pairs — required for `Select` /
    /// `MultiSelect` fields.
    pub choices: Vec<(String, String)>,
    /// Help text shown below the input.
    pub help_text: String,
}

#[derive(serde::Deserialize)]
struct DynamicFieldRepr {
    name: String,
    #[serde(default)]
    label: String,
    field_type: DynamicFieldType,
    required: Option<bool>,
    max_length: Option<usize>,
    min_length: Option<usize>,
    min: Option<f64>,
    max: Option<f64>,
    #[serde(default)]
    choices: Vec<(String, String)>,
    #[serde(default)]
    help_text: String,
}

impl From<DynamicFieldRepr> for DynamicField {
    fn from(r: DynamicFieldRepr) -> Self {
        let required = r
            .required
            .unwrap_or(r.field_type != DynamicFieldType::Boolean);
        Self {
            name: r.name,
            label: r.label,
            field_type: r.field_type,
            required,
            max_length: r.max_length,
            min_length: r.min_length,
            min: r.min,
            max: r.max,
            choices: r.choices,
            help_text: r.help_text,
        }
    }
}

/// Runtime JSON-schema driven form.
///
/// Build a form from a JSON array of field descriptors (useful for
/// survey-style forms configured by operators at runtime), bind POST
/// data to it, validate, and read the cleaned values.
///
/// ## Schema format
///
/// ```json
/// [
///   {"name": "title",    "field_type": "text",    "required": true, "max_length": 200},
///   {"name": "rating",   "field_type": "integer",  "required": true, "min": 1, "max": 5},
///   {"name": "category", "field_type": "select",   "required": true,
///    "choices": [["tech", "Technology"], ["news", "News"]]},
///   {"name": "notes",    "field_type": "textarea", "required": false}
/// ]
/// ```
///
/// ## Usage
///
/// ```ignore
/// let schema = serde_json::from_str(schema_json)?;
/// let mut form = DynamicForm::from_schema(schema);
/// form.bind(form_data);
/// if form.is_valid() {
///     let data = form.cleaned_data().unwrap();
///     println!("{}", data["title"]);
/// }
/// ```
pub struct DynamicForm {
    fields: Vec<DynamicField>,
    /// Every submitted value per key; a `<select multiple>` repeats its key.
    data: Option<HashMap<String, Vec<String>>>,
}

impl DynamicForm {
    /// Build a form from a pre-parsed list of field descriptors.
    pub fn from_schema(fields: Vec<DynamicField>) -> Self {
        Self { fields, data: None }
    }

    /// Build a form from a JSON value (`serde_json::Value::Array`).
    ///
    /// # Errors
    /// [`serde_json::Error`] when the JSON doesn't match the schema format.
    pub fn from_json(schema: Value) -> Result<Self, serde_json::Error> {
        let fields: Vec<DynamicField> = serde_json::from_value(schema)?;
        Ok(Self::from_schema(fields))
    }

    /// Bind a form payload (typically from `axum::Form<HashMap<...>>`).
    ///
    /// A map holds one value per key, so a `MultiSelect` value here is
    /// comma-separated. Use [`Self::bind_pairs`] for `<select multiple>`.
    pub fn bind(&mut self, data: HashMap<String, String>) {
        let multi = |name: &str| {
            self.fields
                .iter()
                .any(|f| f.name == name && f.field_type == DynamicFieldType::MultiSelect)
        };
        let data = data
            .into_iter()
            .map(|(k, v)| {
                let values = if multi(&k) {
                    v.split(',').map(|p| p.trim().to_owned()).collect()
                } else {
                    vec![v]
                };
                (k, values)
            })
            .collect();
        self.data = Some(data);
    }

    /// Bind a payload that may repeat keys (`axum::Form<Vec<(String, String)>>`).
    /// Each repeat is one `MultiSelect` value; other fields keep the last.
    pub fn bind_pairs(&mut self, pairs: impl IntoIterator<Item = (String, String)>) {
        let mut data: HashMap<String, Vec<String>> = HashMap::new();
        for (k, v) in pairs {
            data.entry(k).or_default().push(v);
        }
        self.data = Some(data);
    }

    /// The field descriptors for this form (useful for template rendering).
    pub fn fields(&self) -> &[DynamicField] {
        &self.fields
    }

    /// Validate the bound data. Returns all errors.
    ///
    /// Returns empty `FormErrors` when the form is not yet bound.
    pub fn validate(&self) -> FormErrors {
        let mut errors = FormErrors::default();
        let Some(data) = &self.data else {
            return errors;
        };

        for field in &self.fields {
            let values = data.get(&field.name).map_or(&[][..], Vec::as_slice);
            let raw_str = values.last().map_or("", String::as_str);
            // A required checkbox must be ticked.
            let missing = match field.field_type {
                DynamicFieldType::Boolean => checkbox(raw_str) != Some(true),
                DynamicFieldType::MultiSelect => values.iter().all(String::is_empty),
                _ => raw_str.is_empty(),
            };
            if field.required && missing {
                errors.add(&field.name, "This field is required.");
                continue;
            }

            match field.field_type {
                DynamicFieldType::Integer => {
                    if !raw_str.is_empty() {
                        match raw_str.parse::<i64>() {
                            Ok(n) => {
                                if let Some(min) = field.min {
                                    if (n as f64) < min {
                                        errors.add(
                                            &field.name,
                                            format!("Ensure this value is ≥ {min}."),
                                        );
                                    }
                                }
                                if let Some(max) = field.max {
                                    if (n as f64) > max {
                                        errors.add(
                                            &field.name,
                                            format!("Ensure this value is ≤ {max}."),
                                        );
                                    }
                                }
                            }
                            Err(_) => errors.add(&field.name, "Enter a whole number."),
                        }
                    }
                }
                DynamicFieldType::Float => {
                    if !raw_str.is_empty() {
                        // NaN and inf pass every bound and serialize as null.
                        match raw_str.parse::<f64>().ok().filter(|n| n.is_finite()) {
                            Some(n) => {
                                if let Some(min) = field.min {
                                    if n < min {
                                        errors.add(
                                            &field.name,
                                            format!("Ensure this value is ≥ {min}."),
                                        );
                                    }
                                }
                                if let Some(max) = field.max {
                                    if n > max {
                                        errors.add(
                                            &field.name,
                                            format!("Ensure this value is ≤ {max}."),
                                        );
                                    }
                                }
                            }
                            None => errors.add(&field.name, "Enter a number."),
                        }
                    }
                }
                DynamicFieldType::Text
                | DynamicFieldType::Textarea
                | DynamicFieldType::Email
                | DynamicFieldType::Url => {
                    let len = raw_str.chars().count();
                    if let Some(max) = field.max_length {
                        if len > max {
                            errors.add(
                                &field.name,
                                format!("Ensure this value has at most {max} characters."),
                            );
                        }
                    }
                    if let Some(min) = field.min_length {
                        if !raw_str.is_empty() && len < min {
                            errors.add(
                                &field.name,
                                format!("Ensure this value has at least {min} characters."),
                            );
                        }
                    }
                    if field.field_type == DynamicFieldType::Email
                        && !raw_str.is_empty()
                        && !is_strict_email(raw_str)
                    {
                        errors.add(&field.name, "Enter a valid email address.");
                    }
                    // `validate_url` takes http(s) only, so script schemes fail too.
                    if field.field_type == DynamicFieldType::Url
                        && !raw_str.is_empty()
                        && crate::core::validators::validate_url(raw_str).is_err()
                    {
                        errors.add(&field.name, "Enter a valid URL.");
                    }
                }
                DynamicFieldType::Select => {
                    if !raw_str.is_empty() && !field.choices.iter().any(|(v, _)| v == raw_str) {
                        errors.add(&field.name, "Select a valid choice.");
                    }
                }
                DynamicFieldType::MultiSelect => {
                    for part in values.iter().filter(|s| !s.is_empty()) {
                        if !field.choices.iter().any(|(v, _)| v == part) {
                            errors.add(&field.name, format!("'{part}' is not a valid choice."));
                        }
                    }
                }
                DynamicFieldType::Date => {
                    if !raw_str.is_empty() {
                        if NaiveDate::parse_from_str(raw_str, "%Y-%m-%d").is_err() {
                            errors.add(&field.name, "Enter a valid date (YYYY-MM-DD).");
                        }
                    }
                }
                DynamicFieldType::Datetime => {
                    if !raw_str.is_empty() {
                        if dateparse::form_datetime(raw_str).is_err() {
                            errors.add(&field.name, "Enter a valid date/time.");
                        }
                    }
                }
                DynamicFieldType::Boolean => {
                    if checkbox(raw_str).is_none() {
                        errors.add(&field.name, "Enter true or false.");
                    }
                }
            }
        }
        errors
    }

    /// `true` when the form is bound and all fields pass validation.
    pub fn is_valid(&self) -> bool {
        self.data.is_some() && self.validate().is_empty()
    }

    /// All validation errors for the currently bound data.
    pub fn errors(&self) -> FormErrors {
        self.validate()
    }

    /// Return cleaned (parsed) values for all fields.
    ///
    /// # Errors
    /// Returns [`FormErrors`] if validation fails. Call [`is_valid`][Self::is_valid]
    /// first if you want to inspect errors separately.
    pub fn cleaned_data(&self) -> Result<HashMap<String, Value>, FormErrors> {
        let errors = self.validate();
        if !errors.is_empty() {
            return Err(errors);
        }
        let empty = HashMap::new();
        let data = self.data.as_ref().unwrap_or(&empty);
        let mut out = HashMap::new();
        for field in &self.fields {
            let values = data.get(&field.name).map_or(&[][..], Vec::as_slice);
            let raw = values.last().map_or("", String::as_str);
            let value = match field.field_type {
                DynamicFieldType::Integer => {
                    if raw.is_empty() {
                        Value::Null
                    } else {
                        let n = raw.parse::<i64>().unwrap_or(0);
                        Value::Number(Number::from(n))
                    }
                }
                DynamicFieldType::Float => {
                    if raw.is_empty() {
                        Value::Null
                    } else {
                        json!(raw.parse::<f64>().unwrap_or(0.0))
                    }
                }
                DynamicFieldType::Boolean => Value::Bool(checkbox(raw) == Some(true)),
                DynamicFieldType::MultiSelect => {
                    let parts: Vec<Value> = values
                        .iter()
                        .filter(|s| !s.is_empty())
                        .map(|s| Value::String(s.to_owned()))
                        .collect();
                    Value::Array(parts)
                }
                _ => {
                    if raw.is_empty() && !field.required {
                        Value::Null
                    } else {
                        Value::String(raw.to_owned())
                    }
                }
            };
            out.insert(field.name.clone(), value);
        }
        Ok(out)
    }
}

/// A JSON object's top-level members as sent.
pub(crate) type RawMembers<'a> = HashMap<String, &'a RawValue>;

/// The text a JSON number is parsed from. A Decimal takes it as sent:
/// serde_json has already rounded it through an f64.
pub(crate) fn json_number_text(field: &FieldSchema, n: &Number, raw: Option<&RawValue>) -> String {
    match raw {
        Some(raw) if field.ty == FieldType::Decimal => raw.get().to_owned(),
        _ => n.to_string(),
    }
}

/// A Bool form value: ticked, unticked, or `None` for anything else.
/// Public for `derive(Form)`'s generated code.
#[doc(hidden)]
pub fn checkbox(raw: &str) -> Option<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Some(true),
        "" | "false" | "0" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// The framework's email check, plus `SmtpMailer`'s parser with `email`.
fn is_strict_email(s: &str) -> bool {
    #[cfg(feature = "email")]
    let parses = crate::email::is_address(s);
    #[cfg(not(feature = "email"))]
    let parses = true;
    parses && crate::core::validators::validate_email(s).is_ok()
}

#[cfg(test)]
mod dynamic_form_tests {
    use super::*;

    fn form(schema: Value) -> DynamicForm {
        DynamicForm::from_json(schema).unwrap()
    }

    /// A time input may post milliseconds; a template form the stored micros.
    #[test]
    fn time_accepts_fractional_seconds() {
        let f = FieldSchema::new("at", "at", FieldType::Time);
        let t = |s| NaiveTime::parse_from_str(s, "%H:%M:%S%.f").unwrap();
        for (raw, want) in [
            ("10:00:00.123", t("10:00:00.123")),
            ("10:00:00.123456", t("10:00:00.123456")),
            ("10:00:05", t("10:00:05")),
            ("10:00", t("10:00:00")),
        ] {
            assert_eq!(
                parse_form_value(&f, Some(raw)).unwrap(),
                SqlValue::Time(want),
                "{raw}"
            );
        }
        assert!(parse_form_value(&f, Some("10:00:00.")).is_err());
    }

    #[test]
    fn multi_select_keeps_every_repeated_value() {
        let mut f = form(json!([{"name": "tags", "field_type": "multi_select",
            "choices": [["a", "A"], ["b", "B"], ["x,y", "XY"]]}]));
        f.bind_pairs([("tags", "a"), ("tags", "x,y")].map(|(k, v)| (k.into(), v.into())));
        assert_eq!(f.cleaned_data().unwrap()["tags"], json!(["a", "x,y"]));
    }

    #[test]
    fn text_length_counts_characters() {
        let mut f = form(json!([{"name": "t", "field_type": "text", "max_length": 3}]));
        f.bind(HashMap::from([("t".into(), "ééé".into())]));
        assert!(f.is_valid(), "{:?}", f.errors());
        // Two bytes, one character.
        let mut f = form(json!([{"name": "t", "field_type": "text", "min_length": 2}]));
        f.bind(HashMap::from([("t".into(), "é".into())]));
        assert!(!f.is_valid(), "min_length counted bytes");
    }

    #[test]
    fn bind_splits_a_multi_select_on_commas() {
        let mut f = form(json!([{"name": "tags", "field_type": "multi_select",
            "choices": [["a", "A"], ["b", "B"]]}, {"name": "t", "field_type": "text"}]));
        f.bind(HashMap::from([
            ("tags".into(), "a, b".into()),
            ("t".into(), "x,y".into()),
        ]));
        let data = f.cleaned_data().unwrap();
        assert_eq!(data["tags"], json!(["a", "b"]));
        assert_eq!(data["t"], json!("x,y"), "only multi-select splits");
    }

    /// A script URL is stored XSS once rendered as a link.
    #[test]
    fn url_field_refuses_script_urls() {
        let mut f = form(json!([{"name": "u", "field_type": "url"}]));
        for bad in [
            "javascript:alert(1)",
            " JaVa\tScRiPt:alert(1)",
            "\u{1}java\nscript:x",
            "data:text/html,<script>x</script>",
            "vbscript:x",
            // Not http(s): refused too.
            "example.com",
            "mailto:a@b.co",
        ] {
            f.bind(HashMap::from([("u".into(), bad.into())]));
            assert!(!f.is_valid(), "{bad:?} accepted");
        }
        for ok in ["https://example.com/a?b#c", "http://x:8080"] {
            f.bind(HashMap::from([("u".into(), ok.into())]));
            assert!(f.is_valid(), "{ok:?}: {:?}", f.errors());
        }
    }

    #[test]
    fn email_field_uses_the_framework_checks() {
        assert!(is_strict_email("a.b+c@example.com"));
        for bad in ["a..b@example.com", "a b@example.com", "a@localhost"] {
            assert!(!is_strict_email(bad), "{bad:?}");
        }
        // Only the `email` feature's address parser refuses the bracketed form.
        #[cfg(feature = "email")]
        assert!(!is_strict_email("<a@example.com>"));
        let mut f = form(json!([{"name": "e", "field_type": "email"}]));
        f.bind(HashMap::from([("e".into(), "nope".into())]));
        assert!(!f.is_valid());
        // Loose but with an `@`: refused.
        f.bind(HashMap::from([("e".into(), "a@localhost".into())]));
        assert!(!f.is_valid());
    }

    #[test]
    fn non_finite_floats_are_refused() {
        let mut f = form(json!([{"name": "n", "field_type": "float", "max": 5.0}]));
        for bad in ["NaN", "inf", "-inf"] {
            f.bind(HashMap::from([("n".into(), bad.into())]));
            assert!(!f.is_valid(), "{bad} accepted");
        }
    }

    #[test]
    fn a_required_checkbox_must_be_ticked() {
        let schema = json!([{"name": "ok", "field_type": "boolean", "required": true}]);
        let mut f = form(schema);
        f.bind(HashMap::new());
        assert!(!f.is_valid());
        f.bind(HashMap::from([("ok".into(), "on".into())]));
        assert!(f.is_valid());
    }

    /// Junk in a checkbox is an error, not ticked.
    #[test]
    fn a_checkbox_refuses_an_unknown_value() {
        let mut f = form(json!([{"name": "ok", "field_type": "boolean"}]));
        f.bind(HashMap::from([("ok".into(), "nope".into())]));
        assert!(!f.errors().get("ok").is_empty(), "nope accepted");
        let required = json!([{"name": "ok", "field_type": "boolean", "required": true}]);
        let mut f = form(required);
        f.bind(HashMap::from([("ok".into(), "nope".into())]));
        assert!(!f.is_valid(), "nope ticked a required box");
        f.bind(HashMap::from([("ok".into(), "Yes".into())]));
        assert_eq!(f.cleaned_data().unwrap()["ok"], json!(true));
    }

    #[test]
    fn a_checkbox_is_optional_by_default() {
        let mut f = form(json!([
            {"name": "ok", "field_type": "boolean"},
            {"name": "t", "field_type": "text"},
        ]));
        f.bind(HashMap::from([("t".into(), "x".into())]));
        assert!(f.is_valid(), "{:?}", f.errors());
        f.bind(HashMap::new());
        assert!(
            !f.errors().get("t").is_empty(),
            "text stays required by default"
        );
    }
}

// ============================================================ ModelForm

/// Runtime ModelForm — parse a string-keyed payload into a typed
/// `(columns, values)` pair against a `T: Model` schema, ready to feed
/// straight into `sql::insert` / `sql::update` / their `_pool` variants.
///
/// The proc-macro `#[derive(ModelForm)]` follows in J.b; this is the
/// runtime engine it'll defer to. End-user shape today:
///
/// ```ignore
/// // POST /posts { title: "hello", body: "world" }
/// let mf: ModelFormFor<Post> = ModelForm::parse(&form_payload)?;
/// let query = mf.into_insert_query();
/// rustango::sql::insert_on(&query, &pool).await?;
/// ```
///
/// Skips server-assigned and generated columns. [`Self::from_json`]
/// refuses a key that names no field; [`Self::parse`] ignores one, since
/// an HTML form also posts its CSRF token and submit button.
#[derive(Debug)]
pub struct ModelFormFor<T: Model> {
    /// Column names in the same declaration order as the model
    /// schema (sans `Auto<T>` PK on create).
    columns: Vec<&'static str>,
    /// Parsed `SqlValue`s, parallel to `columns`.
    values: Vec<SqlValue>,
    /// Opens the superuser-only fields.
    superuser: bool,
    _marker: PhantomData<T>,
}

/// The `unique_together` rules of `schema` another row already holds for the
/// values `value(column)` gives; `except` is the key of the row being edited.
/// Skipped: a partial index, whose predicate may allow the row, and one with
/// a column that has no value or NULL, which never collides.
///
/// # Errors
/// A failed query, logged; the client is not told its cause.
pub(crate) async fn unique_together_clashes<E: ReusableExecutor>(
    schema: &'static ModelSchema,
    value: impl Fn(&str) -> Option<SqlValue>,
    except: Option<&SqlValue>,
    mut executor: E,
) -> Result<Vec<&'static IndexSchema>, FormErrors> {
    let mut clashes = Vec::new();
    for idx in schema.indexes {
        // The INSERT catches a single-column UNIQUE.
        if !idx.unique || idx.columns.len() < 2 || idx.where_clause.is_some() {
            continue;
        }
        let same = |col: &&'static str| {
            let value = value(col).filter(|v| !matches!(v, SqlValue::Null))?;
            Some(WhereExpr::Predicate(Filter::new(col, Op::Eq, value)))
        };
        let Some(mut row) = idx.columns.iter().map(same).collect::<Option<Vec<_>>>() else {
            continue;
        };
        if let (Some(pk), Some(key)) = (schema.primary_key(), except) {
            let other = Filter::new(pk.column, Op::Ne, key.clone());
            row.push(WhereExpr::Predicate(other));
        }
        let query = CountQuery::exists(SelectQuery::new(schema).where_clause(WhereExpr::And(row)));
        // Boxed: an `E::Exec` held across the `.await` would make the future not `Send`.
        let hits = sql::count_rows_on(executor.again(), &query).boxed().await;
        match hits {
            Ok(0) => {}
            Ok(_) => clashes.push(idx),
            Err(e) => {
                let mut errors = FormErrors::default();
                errors.add_non_field(server_error_body("forms::unique_together", &e));
                return Err(errors);
            }
        }
    }
    Ok(clashes)
}

impl<T: Model> ModelFormFor<T> {
    /// Parse + validate a JSON object against `T::SCHEMA`. Convenience
    /// over [`Self::parse`] for apps with JSON request bodies (most
    /// REST handlers): each value keeps its JSON type, as a ViewSet body.
    ///
    /// A missing key or `null` is absent; `null` on a NOT NULL Bool is an error.
    /// A string is parsed by the field's type, so an i64 field accepts both
    /// `42` and `"42"`; a number, bool, array or object that does not fit
    /// (`42` on a string field) is an error. A JSON field stores the value as sent.
    ///
    /// A number sent to a Decimal field has already been read as an f64
    /// here; [`Self::from_json_slice`] keeps its digits.
    ///
    /// # Errors
    /// As [`Self::parse`], plus `FormErrors` with a non-field error
    /// when `value` isn't a JSON object at the top level.
    pub fn from_json(value: &Value) -> Result<Self, FormErrors> {
        Self::from_json_with(value, None)
    }

    /// [`Self::from_json`] from the body bytes, so a number sent to a
    /// Decimal field keeps every digit an f64 would round.
    ///
    /// # Errors
    /// As [`Self::from_json`], plus a non-field error for invalid JSON.
    pub fn from_json_slice(body: &[u8]) -> Result<Self, FormErrors> {
        let value: Value = serde_json::from_slice(body).map_err(|e| {
            let mut errors = FormErrors::default();
            errors.add_non_field(format!("invalid JSON body: {e}"));
            errors
        })?;
        let raw = value
            .is_object()
            .then(|| serde_json::from_slice::<RawMembers<'_>>(body).ok())
            .flatten();
        Self::from_json_with(&value, raw.as_ref())
    }

    fn from_json_with(value: &Value, raw: Option<&RawMembers<'_>>) -> Result<Self, FormErrors> {
        let obj = match value.as_object() {
            Some(o) => o,
            None => {
                let mut errors = FormErrors::default();
                errors.add_non_field("expected JSON object body");
                return Err(errors);
            }
        };
        let mut rejected = FormErrors::default();
        let mut members: body::BodyMap = HashMap::with_capacity(obj.len());
        for (k, v) in obj {
            let Some(field) = T::SCHEMA.scalar_fields().find(|f| f.name == k.as_str()) else {
                rejected.add(k.clone(), "unknown field");
                continue;
            };
            // Absent, a NOT NULL Bool reads as `false`; null must not. Other
            // NOT NULL fields already report null as missing.
            if v.is_null()
                && !field.nullable
                && !absent_is_missing(field)
                && T::SCHEMA.takes_input(field, WriteKind::Insert)
            {
                rejected.add(k.clone(), "This field may not be null.");
                continue;
            }
            // `null` reads as absent.
            if !v.is_null() {
                let raw = raw.and_then(|r| r.get(k)).copied();
                members.insert(k.clone(), body::BodyValue::from_json(v, Some(field), raw));
            }
        }
        let read = |f: &FieldSchema| body::read_member(f, members.get(f.name), Encoding::Json);
        match Self::parse_with(Encoding::Json, |name| obj.contains_key(name), read) {
            Ok(form) if rejected.is_empty() => Ok(form),
            Ok(_) => Err(rejected),
            Err(mut errors) => {
                errors.merge(rejected);
                Err(errors)
            }
        }
    }

    /// Parse + validate `payload` against `T::SCHEMA`. Walks every
    /// scalar field, runs `parse_form_value` per field (which honours
    /// `nullable` + per-type type checks), validates against
    /// `min` / `max` / `max_length` bounds.
    ///
    /// `Auto<T>` PK fields are skipped — the database assigns those
    /// on insert. Other PK fields (manual `i64`, `String`, etc.) are
    /// included; ModelForm treats them as ordinary required fields.
    /// A field you leave out that has a column default is skipped too: an
    /// insert takes the default, an update keeps the stored value.
    ///
    /// # Errors
    /// [`FormErrors`] aggregating every per-field failure (missing,
    /// parse, bound-violation). Multi-error: every issue is reported
    /// together so callers can render a complete error summary.
    pub fn parse(payload: &HashMap<String, String>) -> Result<Self, FormErrors> {
        Self::parse_with(
            Encoding::Form,
            |name| payload.contains_key(name),
            |f| parse_form_value(f, payload.get(f.name).map(String::as_str)),
        )
    }

    fn parse_with(
        encoding: Encoding,
        sent: impl Fn(&str) -> bool,
        read: impl Fn(&FieldSchema) -> Result<SqlValue, FormError>,
    ) -> Result<Self, FormErrors> {
        let mut errors = FormErrors::default();
        let mut columns = Vec::new();
        let mut values = Vec::new();
        for field in T::SCHEMA.scalar_fields() {
            // Server-assigned and generated columns; `into_insert_query` stamps the former.
            if !T::SCHEMA.takes_input(field, WriteKind::Insert) {
                continue;
            }
            // An omitted defaulted field takes the column default.
            if absent_takes_default(field, encoding) && !sent(field.name) {
                continue;
            }
            match read(field) {
                Ok(value) => {
                    if let Err(bound_err) =
                        crate::core::validate_value(T::SCHEMA.name, field, &value)
                    {
                        errors.add(field.name.to_owned(), bound_err.to_string());
                    } else {
                        columns.push(field.column);
                        values.push(value);
                    }
                }
                Err(e) => {
                    errors.add(field.name.to_owned(), e.to_string());
                }
            }
        }
        if errors.is_empty() {
            Ok(Self {
                columns,
                values,
                superuser: false,
                _marker: PhantomData,
            })
        } else {
            Err(errors)
        }
    }

    /// The admin's superuser-only fields (`register_admin_superuser_fields!`)
    /// are locked by default, as in [`ModelForm::acting_superuser`]: the
    /// query leaves them out. `acting_superuser(true)` unlocks them.
    #[cfg(feature = "admin")]
    #[must_use]
    pub fn acting_superuser(mut self, is_superuser: bool) -> Self {
        self.superuser = is_superuser;
        self
    }

    /// The parsed pairs this form's user may write.
    fn into_pairs(self, update: bool) -> Vec<(&'static str, SqlValue)> {
        let mut pairs: Vec<_> = self.columns.into_iter().zip(self.values).collect();
        if !self.superuser {
            let locked = default_locks(T::SCHEMA, update);
            lock_pairs(T::SCHEMA, &locked, update, &mut pairs);
        }
        pairs
    }

    /// Borrow the parsed `(column, value)` pairs without consuming.
    /// Useful for tests + custom dispatch paths that don't want to
    /// build a full `InsertQuery`. Superuser-only fields are still among
    /// them: only the query builders leave those out.
    #[must_use]
    pub fn columns(&self) -> &[&'static str] {
        &self.columns
    }

    /// Borrow the parsed values.
    #[must_use]
    pub fn values(&self) -> &[SqlValue] {
        &self.values
    }

    /// Pre-check every composite
    /// UNIQUE index declared on `T::SCHEMA.indexes` (via
    /// `#[rustango(unique_together = "...")]`) by SELECT-ing the
    /// matching `(col1, col2, ...)` pair from the DB. Hits become
    /// per-field `FormErrors` keyed by *each* column in the conflicting
    /// tuple — a friendly alternative to the raw Postgres
    /// `duplicate key value violates unique constraint "..."` error.
    ///
    /// Pass the optional `pk_value` when validating an UPDATE so the
    /// row being edited isn't reported as its own conflict.
    ///
    /// Partial unique indexes are skipped; the database still enforces them.
    ///
    /// # Errors
    /// Returns the accumulated [`FormErrors`] when any composite
    /// UNIQUE check finds a conflicting row in the DB. A failed query is
    /// logged and lands as a non-field error without its cause.
    pub async fn validate_unique_together(
        &self,
        pool: &Pool,
        pk_value: Option<&SqlValue>,
    ) -> Result<(), FormErrors> {
        let value = |column: &str| {
            let i = self.columns.iter().position(|c| *c == column)?;
            Some(self.values[i].clone())
        };
        let mut errors = FormErrors::default();
        for idx in unique_together_clashes(T::SCHEMA, value, pk_value, pool).await? {
            let label = idx.columns.join(", ");
            let msg = format!("a row with the same ({label}) already exists");
            for col in idx.columns {
                errors.add((*col).to_owned(), msg.clone());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Convert into an [`crate::core::InsertQuery`] ready to feed
    /// `sql::insert(&pool, &query)` or `sql::insert_pool(&query, &pool)`.
    ///
    /// Sets `returning = vec![]` and `on_conflict = None` — for
    /// upsert / RETURNING flows, build the InsertQuery yourself
    /// from `columns()` + `values()`.
    #[must_use]
    pub fn into_insert_query(self) -> InsertQuery {
        let (mut columns, mut values): (Vec<_>, Vec<_>) =
            self.into_pairs(false).into_iter().unzip();
        stamp_auto_timestamps(T::SCHEMA, &mut columns, &mut values);
        InsertQuery {
            model: T::SCHEMA,
            columns,
            values,
            returning: Vec::new(),
            on_conflict: None,
            generated: Vec::new(),
            table_lock_wait: None,
        }
    }

    /// Convert into an [`crate::core::UpdateQuery`] keyed on `pk_value`.
    /// Each parsed field but the key becomes one `Assignment`; the WHERE
    /// clause filters the model's PK column equal to `pk_value`.
    ///
    /// Returns `None` when the model has no primary key (rare; the
    /// macro layer normally requires one).
    #[must_use]
    pub fn into_update_query(self, pk_value: SqlValue) -> Option<UpdateQuery> {
        let pk = T::SCHEMA.primary_key()?;
        // The key names the row; an update does not change it.
        let mut set: Vec<(&'static str, SqlValue)> = self
            .into_pairs(true)
            .into_iter()
            .filter(|(column, _)| *column != pk.column)
            .collect();
        stamp_auto_now(T::SCHEMA, &mut set);
        let assignments: Vec<Assignment> = set
            .into_iter()
            .map(|(column, value)| Assignment {
                column,
                value: value.into(),
            })
            .collect();
        Some(UpdateQuery {
            model: T::SCHEMA,
            set: assignments,
            where_clause: WhereExpr::Predicate(Filter {
                column: pk.column,
                op: Op::Eq,
                value: pk_value,
            }),
            table_lock_wait: None,
        })
    }
}

#[cfg(test)]
mod model_form_tests {
    use super::*;
    use crate::sql::Auto;
    use chrono::DateTime;

    #[derive(crate::Model, Debug)]
    #[rustango(table = "mf_post")]
    #[allow(dead_code)]
    pub struct Post {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 50)]
        pub title: String,
        pub body: Option<String>,
    }

    #[test]
    fn parse_skips_auto_pk_and_accepts_required_string() {
        let mut p: HashMap<String, String> = HashMap::new();
        p.insert("title".into(), "hi".into());
        p.insert("body".into(), "".into());
        let mf: ModelFormFor<Post> = ModelFormFor::<Post>::parse(&p).expect("valid");
        // Auto<i64> PK skipped → title + body present.
        assert_eq!(mf.columns(), &["title", "body"]);
    }

    #[test]
    fn parse_collects_multiple_errors() {
        let mut p: HashMap<String, String> = HashMap::new();
        // title missing entirely + > max_length when present
        p.insert("title".into(), "x".repeat(100));
        let err = ModelFormFor::<Post>::parse(&p).expect_err("should error");
        // At least the title bound violation surfaces.
        assert!(!err.is_empty(), "errors should be non-empty");
    }

    #[test]
    fn into_insert_query_targets_correct_model() {
        let mut p: HashMap<String, String> = HashMap::new();
        p.insert("title".into(), "hi".into());
        let mf: ModelFormFor<Post> = ModelFormFor::<Post>::parse(&p).expect("valid");
        let q = mf.into_insert_query();
        assert_eq!(q.model.table, "mf_post");
        assert!(q.columns.contains(&"title"));
    }

    #[test]
    fn from_json_parses_object_body() {
        let v = json!({ "title": "from-json", "body": "x" });
        let mf: ModelFormFor<Post> = ModelFormFor::<Post>::from_json(&v).expect("valid");
        assert!(mf.columns().contains(&"title"));
        assert!(mf.columns().contains(&"body"));
    }

    /// A number on a string field is refused, not stored as its text; `"42"` fits.
    #[test]
    fn from_json_keeps_a_numbers_type() {
        let v = json!({ "title": 42 });
        let err = ModelFormFor::<Post>::from_json(&v).expect_err("a number is no string");
        assert!(!err.get("title").is_empty(), "{err:?}");
        let v = json!({ "title": "42" });
        let mf: ModelFormFor<Post> = ModelFormFor::<Post>::from_json(&v).expect("valid");
        assert_eq!(mf.values()[0], SqlValue::String("42".to_owned()));
    }

    #[test]
    fn from_json_rejects_non_object_root() {
        let v = json!(["title", "body"]);
        let err = ModelFormFor::<Post>::from_json(&v).expect_err("array body should error");
        assert!(!err.non_field().is_empty());
    }

    #[test]
    fn from_json_treats_null_as_absent() {
        // body is Option<String> — JSON null should land as
        // SqlValue::Null in the assignments (parse_form_value treats
        // missing-string for nullable as Null).
        let v = json!({ "title": "ok", "body": null });
        let mf: ModelFormFor<Post> = ModelFormFor::<Post>::from_json(&v).expect("valid");
        let body_value = mf
            .columns()
            .iter()
            .position(|c| *c == "body")
            .and_then(|i| mf.values().get(i));
        assert!(matches!(body_value, Some(SqlValue::Null)));
    }

    /// JSON spells NULL `null`, so an empty string stays a string.
    #[test]
    fn from_json_keeps_an_empty_string_apart_from_null() {
        let mf =
            ModelFormFor::<Post>::from_json(&json!({ "title": "t", "body": "" })).expect("valid");
        assert_eq!(mf.values()[1], SqlValue::String(String::new()));
        let mf =
            ModelFormFor::<Post>::from_json(&json!({ "title": "t", "body": null })).expect("valid");
        assert_eq!(mf.values()[1], SqlValue::Null);
    }

    #[derive(crate::Model, Debug)]
    #[rustango(table = "mf_doc")]
    #[allow(dead_code)]
    pub struct Doc {
        #[rustango(primary_key, max_length = 20)]
        pub code: String,
        #[rustango(max_length = 50)]
        pub title: String,
        #[rustango(max_length = 10, default = "'draft'")]
        pub status: String,
        #[rustango(soft_delete)]
        pub deleted_at: Option<DateTime<Utc>>,
    }

    fn doc_input() -> HashMap<String, String> {
        [
            ("code", "a"),
            ("title", "t"),
            ("deleted_at", "2026-01-01T00:00:00Z"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into()
    }

    /// Only a delete or a restore stamps it, and `null` is ignored as well.
    #[test]
    fn no_form_writes_the_soft_delete_column() {
        let mf = ModelFormFor::<Doc>::parse(&doc_input()).expect("valid");
        assert!(!mf.columns().contains(&"deleted_at"));
        let v = json!({ "code": "a", "title": "t", "deleted_at": null });
        let mf = ModelFormFor::<Doc>::from_json(&v).expect("valid");
        assert!(!mf.columns().contains(&"deleted_at"));

        let form = ModelForm::new(Doc::SCHEMA, doc_input());
        assert!(form.is_valid());
        let gone = Doc::SCHEMA.field("deleted_at").expect("field");
        assert!(!form.should_include(gone));
        let form = form.fields(&["title", "deleted_at"]);
        let err = form.validate();
        assert!(err.get("deleted_at")[0].contains("soft-delete"), "{err:?}");
    }

    /// Left out, a defaulted field takes the column default; sent, it counts.
    #[test]
    fn an_omitted_defaulted_field_is_not_required() {
        let mf = ModelFormFor::<Doc>::parse(&doc_input()).expect("the default fills `status`");
        assert_eq!(mf.columns(), &["code", "title"]);
        let v = json!({ "code": "a", "title": "t" });
        let mf = ModelFormFor::<Doc>::from_json(&v).expect("the default fills `status`");
        assert_eq!(mf.columns(), &["code", "title"]);
        let mut sent = doc_input();
        sent.insert("status".into(), "x".repeat(11));
        let err = ModelFormFor::<Doc>::parse(&sent).expect_err("too long");
        assert!(!err.get("status").is_empty(), "{err:?}");
    }

    #[test]
    fn an_update_never_sets_the_key() {
        let mf = ModelFormFor::<Doc>::parse(&doc_input()).expect("valid");
        let q = mf.into_update_query(SqlValue::from("b")).expect("query");
        let set: Vec<_> = q.set.iter().map(|a| a.column).collect();
        assert_eq!(set, ["title"]);
    }

    #[derive(crate::Model, Debug)]
    #[rustango(table = "mf_coded")]
    #[allow(dead_code)]
    pub struct Coded {
        #[rustango(primary_key, max_length = 16)]
        pub code: String,
        #[rustango(max_length = 16)]
        pub note: String,
    }

    /// A new row is not given a key no page could show; an old one still saves.
    #[test]
    fn a_new_row_gets_no_unreachable_key() {
        use crate::core::Model as _;
        let form = |code: &str| -> HashMap<String, String> {
            [("code", code), ("note", "..")]
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .into()
        };
        for code in [".", ".."] {
            assert!(!ModelForm::new(Coded::SCHEMA, form(code)).is_valid());
            assert!(collect_insert_values(Coded::SCHEMA, &form(code), &[]).is_err());
            let old = ModelForm::for_update(Coded::SCHEMA, form(code), code.to_owned().into());
            assert!(old.is_valid(), "{:?}", old.errors());
        }
        assert!(ModelForm::new(Coded::SCHEMA, form("a.")).is_valid());
        assert!(collect_insert_values(Coded::SCHEMA, &form("a."), &[]).is_ok());
    }

    #[derive(crate::Model, Debug)]
    #[rustango(table = "mf_priced")]
    #[allow(dead_code)]
    pub struct Priced {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        pub amount: Option<rust_decimal::Decimal>,
        pub ratio: Option<f64>,
        pub weight: Option<f32>,
    }

    /// A JSON number on a Decimal field keeps the digits it was sent with.
    #[test]
    fn from_json_slice_keeps_decimal_digits() {
        for (body, want) in [
            (
                r#"{"amount": 1.234567890123456789}"#,
                "1.234567890123456789",
            ),
            (
                r#"{"amount": 12345678901234567.89}"#,
                "12345678901234567.89",
            ),
            (r#"{"amount": 10.50}"#, "10.50"),
            (r#"{"amount": 1e3}"#, "1000"),
        ] {
            let mf = ModelFormFor::<Priced>::from_json_slice(body.as_bytes()).expect(body);
            let SqlValue::Decimal(got) = &mf.values()[0] else {
                panic!("{body}: {:?}", mf.values());
            };
            // `to_string` also compares the scale: `10.50` is not `10.5`.
            assert_eq!(got.to_string(), want, "{body}");
        }
        let err = ModelFormFor::<Priced>::from_json_slice(b"[1]").expect_err("array root");
        assert!(!err.non_field().is_empty());
    }

    /// A string key with a NUL byte never parses: Postgres would 500 on it.
    #[test]
    fn a_nul_in_a_string_key_is_refused() {
        let f = FieldSchema::new("code", "code", FieldType::String);
        let err = parse_pk_string(&f, "a\0b").expect_err("nul").to_string();
        assert!(err.contains("NUL"), "{err}");
        assert!(parse_pk_string(&f, "ab").is_ok());
    }

    /// A `\u0000` escape in a value read as JSON text is refused: Postgres
    /// text, jsonb and hstore cannot store it. Plain text still parses.
    #[test]
    fn a_nul_escape_in_json_text_is_refused() {
        let fields = [
            FieldSchema::new("meta", "meta", FieldType::Json),
            FieldSchema::new("tags", "tags", FieldType::Array(ArrayElem::Text)),
            FieldSchema::new("attrs", "attrs", FieldType::HStore),
        ];
        for (f, bad, ok) in [
            (&fields[0], r#"{"k":"a\u0000b"}"#, r#"{"k":"ab"}"#),
            (&fields[1], r#"["a","b\u0000c"]"#, r#"["a","bc"]"#),
            (&fields[2], r#"{"k\u0000":"v"}"#, r#"{"k":"v"}"#),
        ] {
            let err = parse_form_value(f, Some(bad)).expect_err(bad).to_string();
            assert!(err.contains("NUL"), "{bad}: {err}");
            assert!(parse_form_value(f, Some(ok)).is_ok(), "{ok}");
        }
    }

    /// NaN and inf pass every bound; no backend stores them as sent.
    #[test]
    fn non_finite_floats_are_refused() {
        let schema = <Priced as Model>::SCHEMA;
        let (ratio, weight) = (
            schema.field("ratio").unwrap(),
            schema.field("weight").unwrap(),
        );
        for bad in ["NaN", "inf", "-infinity", "1e400"] {
            assert!(parse_form_value(ratio, Some(bad)).is_err(), "f64 `{bad}`");
            assert!(parse_form_value(weight, Some(bad)).is_err(), "f32 `{bad}`");
        }
        assert!(
            parse_form_value(weight, Some("1e40")).is_err(),
            "f32 overflow"
        );
        assert_eq!(
            parse_form_value(ratio, Some("2.5")).unwrap(),
            SqlValue::F64(2.5)
        );
        assert_eq!(
            parse_form_value(weight, Some("2.5")).unwrap(),
            SqlValue::F32(2.5)
        );
    }

    /// JSON null on a NOT NULL field is an error, not an unticked box.
    #[test]
    fn from_json_refuses_null_on_a_not_null_field() {
        let err = ModelFormFor::<Flags>::from_json(&json!({ "on": null }))
            .expect_err("null on a NOT NULL bool");
        assert!(!err.get("on").is_empty(), "{err}");
        let mf = ModelFormFor::<Flags>::from_json(&json!({ "on": true, "maybe": null }))
            .expect("null on a nullable bool");
        assert_eq!(mf.values(), [SqlValue::Bool(true), SqlValue::Null]);
    }

    #[derive(crate::Model, Debug)]
    #[rustango(table = "mf_flags")]
    #[allow(dead_code)]
    pub struct Flags {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        pub on: bool,
        pub maybe: Option<bool>,
    }

    #[derive(crate::Model, Debug)]
    #[rustango(table = "mf_stamped")]
    #[allow(dead_code)]
    pub struct Stamped {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 50)]
        pub title: String,
        #[rustango(auto_now_add)]
        pub created_at: Auto<DateTime<Utc>>,
        #[rustango(auto_now)]
        pub updated_at: Auto<DateTime<Utc>>,
    }

    /// An update restamps `auto_now`, never `auto_now_add`.
    #[test]
    fn into_update_query_restamps_only_auto_now() {
        let p = HashMap::from([("title".to_owned(), "t".to_owned())]);
        let q = ModelFormFor::<Stamped>::parse(&p)
            .expect("valid")
            .into_update_query(SqlValue::I64(1))
            .expect("pk");
        let cols: Vec<&str> = q.set.iter().map(|a| a.column).collect();
        assert_eq!(cols, ["title", "updated_at"]);
    }

    #[derive(crate::Model, Debug)]
    #[rustango(table = "mf_blank")]
    #[allow(dead_code)]
    pub struct Blank {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(blank, max_length = 20)]
        pub note: String,
        #[rustango(max_length = 20)]
        pub name: String,
    }

    #[test]
    fn empty_value_on_a_blank_field_is_an_empty_string() {
        let p = HashMap::from([
            ("note".to_owned(), String::new()),
            ("name".to_owned(), "n".to_owned()),
        ]);
        let mf = ModelFormFor::<Blank>::parse(&p).expect("blank accepts empty");
        assert_eq!(mf.values()[0], SqlValue::String(String::new()));
        assert!(ModelForm::new(<Blank as Model>::SCHEMA, p.clone()).is_valid());
        let name = <Blank as Model>::SCHEMA.field("name").unwrap();
        assert!(matches!(
            parse_form_value(name, Some("")),
            Err(FormError::Missing { .. })
        ));
    }

    #[test]
    fn into_insert_query_stamps_auto_timestamps() {
        let p = HashMap::from([("title".to_owned(), "t".to_owned())]);
        let q = ModelFormFor::<Stamped>::parse(&p)
            .expect("valid")
            .into_insert_query();
        assert_eq!(q.columns, ["title", "created_at", "updated_at"]);
    }

    #[test]
    fn from_json_rejects_an_unknown_key() {
        let err = ModelFormFor::<Post>::from_json(&json!({ "title": "t", "titel": 1 }))
            .expect_err("unknown key");
        assert!(!err.get("titel").is_empty(), "{err}");
        // With a parse error too, both are reported.
        let err = ModelFormFor::<Post>::from_json(&json!({ "titel": 1 }))
            .expect_err("unknown key and missing title");
        assert!(!err.get("titel").is_empty(), "{err}");
        assert!(!err.get("title").is_empty(), "{err}");
        // A server-assigned field is known, so it is ignored rather than refused.
        ModelFormFor::<Post>::from_json(&json!({ "id": 9, "title": "t" })).expect("known key");
    }

    /// A Bool accepts only the known spellings; junk is not `true`.
    #[test]
    fn bool_parse_is_strict() {
        let on = <Flags as Model>::SCHEMA.field("on").unwrap();
        for (raw, want) in [
            ("on", true),
            ("Yes", true),
            ("1", true),
            ("TRUE", true),
            ("false", false),
            ("0", false),
            ("off", false),
            ("NO", false),
            ("", false),
        ] {
            assert_eq!(
                parse_form_value(on, Some(raw)).unwrap(),
                SqlValue::Bool(want),
                "{raw:?}"
            );
        }
        assert!(parse_form_value(on, Some("nope")).is_err());
    }

    #[test]
    fn absent_nullable_bool_is_null_not_false() {
        let mf = ModelFormFor::<Flags>::from_json(&json!({ "maybe": null })).expect("valid");
        let get = |col: &str| {
            let i = mf.columns().iter().position(|c| *c == col).unwrap();
            mf.values()[i].clone()
        };
        assert_eq!(get("on"), SqlValue::Bool(false));
        assert_eq!(get("maybe"), SqlValue::Null);
    }

    #[test]
    fn parse_absent_nullable_bool_is_null() {
        let mf = ModelFormFor::<Flags>::parse(&HashMap::new()).expect("valid");
        let get = |col: &str| {
            let i = mf.columns().iter().position(|c| *c == col).unwrap();
            mf.values()[i].clone()
        };
        assert_eq!(get("on"), SqlValue::Bool(false));
        assert_eq!(get("maybe"), SqlValue::Null);
    }

    #[test]
    fn into_update_query_filters_on_pk() {
        let mut p: HashMap<String, String> = HashMap::new();
        p.insert("title".into(), "edited".into());
        // `body` is `Option<String>` and absent → parsed as
        // `SqlValue::Null` (valid for a nullable column) and
        // included in the assignment list. Two assignments expected:
        // title (edited) + body (NULL).
        let mf: ModelFormFor<Post> = ModelFormFor::<Post>::parse(&p).expect("valid");
        let q = mf
            .into_update_query(SqlValue::I64(42))
            .expect("model has PK");
        assert_eq!(q.set.len(), 2);
        match &q.where_clause {
            WhereExpr::Predicate(f) => {
                assert_eq!(f.column, "id");
                assert_eq!(f.value, SqlValue::I64(42));
            }
            _ => panic!("wrong where shape"),
        }
    }

    // ---- ModelForm field-include / field-exclude semantics ----

    /// `<Post as crate::core::Model>::SCHEMA` shorthand for the
    /// builder tests below.
    fn post_schema() -> &'static ModelSchema {
        <Post as Model>::SCHEMA
    }

    #[test]
    fn modelform_default_includes_all_non_pk_non_auto_fields() {
        let form = ModelForm::new(post_schema(), HashMap::new());
        // Post: id is auto-PK (excluded), title + body remain.
        let included = form.included_field_names();
        assert_eq!(included, vec!["title", "body"]);
    }

    #[derive(crate::Model, Debug)]
    #[rustango(table = "mf_tag")]
    #[allow(dead_code)]
    pub struct Tag {
        #[rustango(primary_key, max_length = 32)]
        pub slug: String,
        #[rustango(max_length = 64)]
        pub name: String,
    }

    /// A natural PK is form input on insert, and pinned on update.
    #[test]
    fn modelform_keeps_a_natural_pk_on_insert_only() {
        let schema = <Tag as Model>::SCHEMA;
        let insert = ModelForm::new(schema, HashMap::new());
        assert_eq!(insert.included_field_names(), vec!["slug", "name"]);
        let update = ModelForm::for_update(schema, HashMap::new(), SqlValue::String("go".into()));
        assert_eq!(update.included_field_names(), vec!["name"]);
    }

    #[test]
    fn modelform_fields_restricts_to_named_set() {
        let form = ModelForm::new(post_schema(), HashMap::new()).fields(&["title"]);
        assert_eq!(form.included_field_names(), vec!["title"]);
    }

    #[test]
    fn modelform_exclude_drops_named_fields() {
        let form = ModelForm::new(post_schema(), HashMap::new()).exclude(&["body"]);
        assert_eq!(form.included_field_names(), vec!["title"]);
    }

    #[test]
    fn modelform_exclude_and_fields_compose() {
        // `.fields()` whitelists, then `.exclude()` removes —
        // `fields(...)` first, then `exclude(...)` on top.
        let form = ModelForm::new(post_schema(), HashMap::new())
            .fields(&["title", "body"])
            .exclude(&["body"]);
        assert_eq!(form.included_field_names(), vec!["title"]);
    }

    #[test]
    fn modelform_exclude_cannot_re_enable_pk_or_auto() {
        // Auto / PK fields are always excluded regardless of the
        // exclude list (excluding `id` doesn't change anything).
        let form = ModelForm::new(post_schema(), HashMap::new()).exclude(&["id"]);
        // title + body still present (id was already excluded).
        assert_eq!(form.included_field_names(), vec!["title", "body"]);
    }

    #[cfg(feature = "admin")]
    #[derive(crate::Model, Debug)]
    #[rustango(table = "mf_account")]
    #[allow(dead_code)]
    pub struct Account {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 32)]
        pub name: String,
        pub is_staff: bool,
        #[rustango(max_length = 32)]
        pub owner: String,
    }

    #[cfg(feature = "admin")]
    crate::register_admin_superuser_fields!(Account, Add, [is_staff]);
    #[cfg(feature = "admin")]
    crate::register_admin_superuser_fields!(Account, Change, [owner]);

    /// A non-superuser form leaves the superuser-only fields out, as the admin does.
    #[cfg(feature = "admin")]
    #[test]
    fn modelform_locks_superuser_fields_for_a_non_superuser() {
        let schema = <Account as Model>::SCHEMA;
        let data: HashMap<String, String> = [("name", "a"), ("is_staff", "true"), ("owner", "o")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let add = ModelForm::new(schema, data.clone()).acting_superuser(false);
        assert_eq!(add.included_field_names(), vec!["name", "owner"]);
        // A locked NOT NULL flag stores `false`, not the posted `true`.
        let prep = add.prepare_save().expect("valid");
        let at = prep.columns.iter().position(|c| *c == "is_staff");
        assert_eq!(at.map(|i| &prep.values[i]), Some(&SqlValue::Bool(false)));
        let su = ModelForm::new(schema, data.clone()).acting_superuser(true);
        assert_eq!(su.included_field_names(), vec!["name", "is_staff", "owner"]);
        // With no acting user stated, the lock still applies.
        let unstated = ModelForm::new(schema, data.clone());
        assert_eq!(unstated.included_field_names(), vec!["name", "owner"]);
        let change = ModelForm::for_update(schema, data, SqlValue::I64(1)).acting_superuser(false);
        assert_eq!(change.included_field_names(), vec!["name", "is_staff"]);
    }

    /// The typed form locks the same fields, by what its query does.
    #[cfg(feature = "admin")]
    #[test]
    fn modelform_for_locks_superuser_fields_like_modelform() {
        let form = || {
            let sent = serde_json::json!({ "name": "a", "is_staff": true, "owner": "o" });
            ModelFormFor::<Account>::from_json(&sent).expect("valid")
        };
        let staff = |q: &InsertQuery| {
            let at = q.columns.iter().position(|c| *c == "is_staff").unwrap();
            q.values[at].clone()
        };
        assert_eq!(staff(&form().into_insert_query()), SqlValue::Bool(false));
        let su = form().acting_superuser(true).into_insert_query();
        assert_eq!(staff(&su), SqlValue::Bool(true));

        let set = |f: ModelFormFor<Account>| -> Vec<&'static str> {
            let q = f.into_update_query(SqlValue::I64(1)).unwrap();
            q.set.iter().map(|a| a.column).collect()
        };
        assert_eq!(set(form()), ["name", "is_staff"]);
        assert_eq!(set(form().acting_superuser(false)), ["name", "is_staff"]);
        assert_eq!(
            set(form().acting_superuser(true)),
            ["name", "is_staff", "owner"]
        );
    }

    #[test]
    fn modelform_exclude_unknown_field_is_a_no_op() {
        let form = ModelForm::new(post_schema(), HashMap::new()).exclude(&["nope"]);
        assert_eq!(form.included_field_names(), vec!["title", "body"]);
    }

    // ---- prepare_save / PreparedSave (commit=False) ----

    /// A form's database error shows no driver text; only `source()` has it.
    #[test]
    fn database_error_display_withholds_the_driver_text() {
        use std::error::Error as _;
        const LEAK: &str = "pg-prod-01.internal:5432 relation \"secret_ledger\"";
        let err = ModelFormError::from(ExecError::Driver(sqlx::Error::Protocol(LEAK.into())));
        let shown = err.to_string();
        for marker in ["pg-prod-01", "5432", "secret_ledger"] {
            assert!(!shown.contains(marker), "{shown}");
        }
        let cause = err.source().expect("the driver error is the source");
        assert!(cause.to_string().contains("secret_ledger"), "{cause}");
    }

    #[test]
    fn prepare_save_returns_validation_error_when_form_invalid() {
        // title is required (non-nullable String) — omitting it
        // surfaces as a FormError::Missing through validate().
        let p: HashMap<String, String> = HashMap::new();
        let form = ModelForm::new(post_schema(), p);
        let err = form.prepare_save().expect_err("should fail validation");
        assert!(matches!(err, ModelFormError::Validation(_)));
    }

    #[test]
    fn prepare_save_walks_only_form_supplied_fields_on_insert() {
        let mut p: HashMap<String, String> = HashMap::new();
        p.insert("title".into(), "ok".into());
        // body deliberately omitted from form — `parse_form_value`
        // treats an absent nullable as `SqlValue::Null` and includes
        // it, so the prepared write set carries both columns.
        let prep = ModelForm::new(post_schema(), p)
            .prepare_save()
            .expect("valid");
        assert!(prep.is_insert(), "no pk_value supplied → INSERT");
        assert!(prep.has("title"));
        assert!(prep.has("body"));
    }

    #[test]
    fn prepared_save_set_adds_missing_field() {
        let mut p: HashMap<String, String> = HashMap::new();
        p.insert("title".into(), "ok".into());
        let form = ModelForm::new(post_schema(), p).exclude(&["body"]);
        let mut prep = form.prepare_save().expect("valid");
        assert!(!prep.has("body"), "body was excluded by the form");
        prep.set("body", SqlValue::String("late binding".into()));
        assert!(
            prep.has("body"),
            "set() should have added body to the write set"
        );
    }

    #[test]
    fn prepared_save_set_overrides_existing_field() {
        let mut p: HashMap<String, String> = HashMap::new();
        p.insert("title".into(), "from-form".into());
        let mut prep = ModelForm::new(post_schema(), p)
            .prepare_save()
            .expect("valid");
        prep.set("title", SqlValue::String("override".into()));
        // The override should fully replace, not duplicate — search
        // by FieldSchema for the column name then count occurrences.
        let title_col = post_schema()
            .scalar_fields()
            .find(|f| f.name == "title")
            .unwrap()
            .column;
        assert_eq!(
            prep.columns.iter().filter(|c| **c == title_col).count(),
            1,
            "title should appear exactly once"
        );
    }

    #[test]
    fn prepared_save_unset_drops_field_from_write_set() {
        let mut p: HashMap<String, String> = HashMap::new();
        p.insert("title".into(), "ok".into());
        let mut prep = ModelForm::new(post_schema(), p)
            .prepare_save()
            .expect("valid");
        assert!(prep.has("body"));
        prep.unset("body");
        assert!(!prep.has("body"), "unset() should drop body");
    }

    #[test]
    fn prepared_save_set_unknown_field_is_a_noop() {
        let mut p: HashMap<String, String> = HashMap::new();
        p.insert("title".into(), "ok".into());
        let mut prep = ModelForm::new(post_schema(), p)
            .prepare_save()
            .expect("valid");
        prep.set("nonexistent", SqlValue::I64(0));
        // No new column should appear in the prepared write set.
        assert!(
            prep.columns.iter().all(|c| *c != "nonexistent"),
            "unknown field name should not pollute the write set"
        );
    }

    #[test]
    fn prepare_save_carries_pk_for_update_path() {
        let mut p: HashMap<String, String> = HashMap::new();
        p.insert("title".into(), "edited".into());
        let prep = ModelForm::for_update(post_schema(), p, SqlValue::I64(42))
            .prepare_save()
            .expect("valid");
        assert!(!prep.is_insert(), "pk_value was supplied → UPDATE");
    }
}
