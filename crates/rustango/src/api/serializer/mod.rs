//! Serializers — typed JSON built from model instances.
//!
//! A serializer is a struct that maps a [`Model`](crate::Model) to a JSON shape.
//! Field attributes decide what is included, renamed or left out.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::Serializer;
//! use rustango::api::serializer::ModelSerializer;
//!
//! #[derive(Serializer, serde::Deserialize, Default)]
//! #[serializer(model = Post)]
//! pub struct PostSerializer {
//!     pub id:         i64,
//!     pub title:      String,
//!     #[serializer(read_only)]
//!     pub created_at: chrono::DateTime<chrono::Utc>,
//!     #[serializer(write_only)]
//!     pub secret:     String,
//!     #[serializer(source = "body")]
//!     pub content:    String,
//!     #[serializer(skip)]
//!     pub tag_ids:    Vec<i64>,   // set manually: s.tag_ids = post.tags_m2m().all(&pool).await?
//! }
//!
//! // Serialize:
//! let s = PostSerializer::from_model(&post);
//! let json = s.to_value();
//!
//! // Serialize many:
//! let json_array = PostSerializer::many_to_value(&posts);
//! ```
//!
//! ## Field attributes
//!
//! | Attribute | Effect on `from_model` | Effect on JSON output | Effect on `writable_fields` |
//! |---|---|---|---|
//! | *(none)* | mapped from model | included | yes |
//! | `read_only` | mapped from model | included | no |
//! | `write_only` | `Default::default()` | excluded | yes |
//! | `source = "x"` | mapped from `model.x` | included | yes |
//! | `skip` | `Default::default()` | included | no |
//! | `method = "fn"` | calls `Self::fn(&model)` | included | no |
//! | `nested` | reads `model.<field>.value()` then `Child::from_model(parent)` | included | no |
//! | `nested(strict)` | the same, but panics when the FK is not loaded | included; `null` from a ViewSet when not loaded | no |
//! | `many = TagSerializer` | starts empty; fill it with the `set_<field>(&[Tag])` helper | included | no |
//! | `slug = "name"` | clones `model.<source>.value()?.name` | included | no |
//! | `requires_perm = "x"` | default in `from_model_in` without codename `x` | left out of `to_value_in` without it | yes; a ViewSet write sending it without `x` is a 403 |
//! | `method = "fn", context` | calls `Self::fn(&model, &ctx)` | included | no |
//! | `validate = "fn"` | per-field validator, run by `Self::validate(&self)` | n/a | n/a |
//! | `max_length = N` | caps string length on write | n/a | n/a |
//! | `min_length = N` | requires a minimum string length on write | n/a | n/a |
//! | `min = N` / `max = N` | inclusive integer bounds on write | n/a | n/a |
//!
//! ## Field validators
//!
//! `max_length`, `min_length`, `min` and `max` are checked on write,
//! that is on create and update through a ViewSet, and a failure
//! becomes a `400`.
//!
//! You often need no attribute at all: every writable field is
//! checked against the model's [`crate::core::FieldSchema`], which
//! carries `max_length`, `min`, `max` and `choices`. An attribute
//! overrides what the model says. `min_length` has no model column,
//! so it only exists here. String length counts characters.
//!
//! For any other rule use `validate = "fn"` on a field, or the
//! container `validate` across fields.
//!
//! ## Nested serializers: `#[serializer(nested)]`
//!
//! When the field is another serializer and `select_related` already
//! loaded the FK, the macro walks the FK for you:
//!
//! ```ignore
//! #[derive(Serializer, serde::Deserialize, Default)]
//! #[serializer(model = Post)]
//! struct PostWithAuthor {
//!     pub id: i64,
//!     pub title: String,
//!     #[serializer(nested)]
//!     pub author: AuthorSerializer,
//! }
//! ```
//!
//! If the FK was not loaded, the field falls back to
//! `Default::default()` instead of panicking, so production degrades
//! gently. Use `#[serializer(nested(strict))]` to panic instead,
//! which is useful in tests.
//!
//! For a list of children, use
//! `#[serializer(many = ChildSerializer)]`. The macro emits a
//! `set_<field>(&[Child])` setter. Fetch the children yourself and
//! call it after `from_model`, or let a ViewSet's `prefetch_related`
//! fill it.
//!
//! ## Computed fields: `#[serializer(method = "fn")]`
//!
//! The macro calls `Self::fn(&model)` to fill the field:
//!
//! ```ignore
//! impl PostSerializer {
//!     fn excerpt(model: &Post) -> String {
//!         model.body.chars().take(80).collect::<String>() + "…"
//!     }
//! }
//!
//! #[derive(Serializer, serde::Deserialize, Default)]
//! #[serializer(model = Post)]
//! struct PostSerializer {
//!     pub title: String,
//!     #[serializer(method = "excerpt")]
//!     pub excerpt: String,
//! }
//! ```
//!
//! ## Validation
//!
//! For rules that span fields, write `validate(&self)` on the
//! serializer:
//!
//! ```ignore
//! impl PostSerializer {
//!     pub fn validate(&self) -> Result<(), rustango::forms::FormErrors> {
//!         let mut errors = rustango::forms::FormErrors::default();
//!         if self.title.is_empty() {
//!             errors.add("title", "title cannot be empty");
//!         }
//!         if errors.is_empty() { Ok(()) } else { Err(errors) }
//!     }
//! }
//! ```
//!
//! For one field, put `#[serializer(validate = "fn_name")]` on it and
//! write `fn fn_name(value: &T) -> Result<(), String>` as an
//! associated method. The generated `validate(&self)` collects every
//! field's result into one `FormErrors`.

mod guards;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod request;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod validate_in;

/// For the derive: what a `validate_in` check ends with.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[doc(hidden)]
pub use crate::api::viewset::HookError;
#[doc(hidden)]
pub use guards::FieldGuards;
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use validate_in::ValidateCtx;

use serde_json::Value;

/// A relation field read by `#[serializer(nested)]` and `slug`. A nullable
/// `Option<ForeignKey<T>>` renders into an `Option` field, so NULL is `null`.
#[doc(hidden)]
pub trait LoadedRelation {
    type Target;
    /// The serializer field type for a rendered value `V`.
    type Field<V>;
    /// `map` the loaded parent; `unloaded` runs when the FK is set but not loaded.
    fn render<V>(
        &self,
        map: impl FnOnce(&Self::Target) -> V,
        unloaded: impl FnOnce() -> V,
    ) -> Self::Field<V>;
    /// `None` for a NULL FK, else the parent when loaded.
    fn loaded_state(&self) -> Option<Option<&Self::Target>>;
}

impl<T, K, On> LoadedRelation for crate::sql::ForeignKey<T, K, On> {
    type Target = T;
    type Field<V> = V;
    fn render<V>(&self, map: impl FnOnce(&T) -> V, unloaded: impl FnOnce() -> V) -> V {
        self.value().map_or_else(unloaded, map)
    }
    fn loaded_state(&self) -> Option<Option<&T>> {
        Some(self.value())
    }
}

impl<R: LoadedRelation> LoadedRelation for Option<R> {
    type Target = R::Target;
    type Field<V> = Option<R::Field<V>>;
    fn render<V>(
        &self,
        map: impl FnOnce(&R::Target) -> V,
        unloaded: impl FnOnce() -> V,
    ) -> Option<R::Field<V>> {
        self.as_ref().map(|r| r.render(map, unloaded))
    }
    fn loaded_state(&self) -> Option<Option<&R::Target>> {
        self.as_ref().and_then(LoadedRelation::loaded_state)
    }
}

/// `out[key]`, a `nested` field rendered from `rel`: `null` when `strict` and
/// the FK is set but not loaded (its scope hid the row), else the loaded
/// child's own unloaded strict fields nulled. Not public API.
#[doc(hidden)]
pub fn null_unloaded_nested<R, S>(rel: &R, strict: bool, out: &mut Value, key: &str)
where
    R: LoadedRelation,
    S: ModelSerializer<Model = R::Target>,
{
    // Absent: `requires_perm` or `skip_serializing_if` left it out.
    let Some(slot) = out.get_mut(key) else {
        return;
    };
    match rel.loaded_state() {
        None => {}
        Some(None) if strict => *slot = Value::Null,
        Some(None) => {}
        Some(Some(parent)) => S::null_unloaded(parent, slot),
    }
}

/// The table of the rows a relation field reads, for
/// [`ModelSerializer::related_tables`].
#[doc(hidden)]
pub fn relation_table<M, R>(_field: impl Fn(&M) -> &R) -> &'static str
where
    R: LoadedRelation,
    R::Target: crate::core::Model,
{
    <R::Target as crate::core::Model>::SCHEMA.table
}

/// Who a serializer renders for: the caller, the codenames they hold and
/// the request they sent. A ViewSet builds one per request;
/// [`Self::anonymous`] holds nothing.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct SerializerContext {
    user_id: Option<crate::core::UserId>,
    superuser: bool,
    codenames: Vec<String>,
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    request: Option<std::sync::Arc<request::RequestView>>,
}

/// The user and the superuser flag only: a request holds secrets.
impl std::fmt::Debug for SerializerContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerializerContext")
            .field("user_id", &self.user_id)
            .field("superuser", &self.superuser)
            .finish_non_exhaustive()
    }
}

impl SerializerContext {
    /// No caller: every `requires_perm` field is hidden.
    #[must_use]
    pub fn anonymous() -> Self {
        Self::default()
    }

    /// A signed-in caller holding `codenames`; a superuser holds every one.
    #[must_use]
    pub fn for_user(
        user_id: crate::core::UserId,
        is_superuser: bool,
        codenames: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            user_id: Some(user_id),
            superuser: is_superuser,
            codenames: codenames.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// The signed-in caller, if any.
    #[must_use]
    pub fn user_id(&self) -> Option<crate::core::UserId> {
        self.user_id
    }

    /// Whether the caller is a superuser.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.superuser
    }

    /// Whether the caller holds `codename`. Compared exactly.
    #[must_use]
    pub fn has_perm(&self, codename: &str) -> bool {
        self.superuser || self.codenames.iter().any(|c| c == codename)
    }
}

/// A `nested` or `many` field rendered for a context. Not public API.
#[doc(hidden)]
pub trait RenderIn {
    /// The serializer it renders through.
    type Ser: ModelSerializer;
    fn render_in(&self, ctx: &SerializerContext) -> Value;
    /// Whether rendering reads the context's codenames.
    fn uses_context() -> bool;
}

impl<S: ModelSerializer> RenderIn for S {
    type Ser = S;
    fn render_in(&self, ctx: &SerializerContext) -> Value {
        self.to_value_in(ctx)
    }
    fn uses_context() -> bool {
        S::uses_context()
    }
}

impl<T: RenderIn> RenderIn for Option<T> {
    type Ser = T::Ser;
    fn render_in(&self, ctx: &SerializerContext) -> Value {
        self.as_ref().map_or(Value::Null, |v| v.render_in(ctx))
    }
    fn uses_context() -> bool {
        T::uses_context()
    }
}

impl<T: RenderIn> RenderIn for Vec<T> {
    type Ser = T::Ser;
    fn render_in(&self, ctx: &SerializerContext) -> Value {
        Value::Array(self.iter().map(|v| v.render_in(ctx)).collect())
    }
    fn uses_context() -> bool {
        T::uses_context()
    }
}

/// A child queryset a ViewSet prefetch narrows, type-erased. Not public API.
#[doc(hidden)]
pub type ChildQuery = dyn std::any::Any + Send + Sync;

/// One `many` relation to fill on a page of rendered rows, or (at mount) to
/// check. The derive hands it to [`Self::run`]. Not public API.
#[doc(hidden)]
pub struct PrefetchBatch<'a, S: ModelSerializer> {
    children: Option<&'a ChildQuery>,
    load: Option<PrefetchLoad<'a, S>>,
}

struct PrefetchLoad<'a, S: ModelSerializer> {
    models: &'a [S::Model],
    out: &'a mut [S],
    pool: &'a crate::sql::Pool,
    scope: &'a (dyn Fn(&'static crate::core::ModelSchema) -> Vec<crate::core::WhereExpr>
             + Send
             + Sync),
    ctx: &'a SerializerContext,
}

/// What [`PrefetchBatch::run`] returns. Not public API.
#[doc(hidden)]
#[non_exhaustive]
pub enum PrefetchRun<'a> {
    /// A mount check: the child table when the relation and child
    /// queryset fit, or why not.
    Checked(Result<&'static str, String>),
    /// The query that fills the field.
    Load(
        std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), crate::sql::ExecError>> + Send + 'a>,
        >,
    ),
}

impl<'a, S: ModelSerializer> PrefetchBatch<'a, S> {
    /// A mount-time check of the relation and `children`.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn check(children: Option<&'a ChildQuery>) -> Self {
        Self {
            children,
            load: None,
        }
    }

    /// Fill `out` (rendered from `models`, in order) from one query, its
    /// child rows narrowed by `scope` of their table.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn load(
        (models, out): (&'a [S::Model], &'a mut [S]),
        pool: &'a crate::sql::Pool,
        children: Option<&'a ChildQuery>,
        scope: &'a (dyn Fn(&'static crate::core::ModelSchema) -> Vec<crate::core::WhereExpr>
                 + Send
                 + Sync),
        ctx: &'a SerializerContext,
    ) -> Self {
        Self {
            children,
            load: Some(PrefetchLoad {
                models,
                out,
                pool,
                scope,
                ctx,
            }),
        }
    }

    /// Load `relation`'s rows of `I`'s model and hand each parent's to `set`.
    pub fn run<I>(
        self,
        relation: &'static str,
        set: fn(&mut S, &[I::Model], &SerializerContext),
    ) -> PrefetchRun<'a>
    where
        S: Send,
        S::Model: crate::core::Model + crate::sql::HasPkValue + Sync,
        I: ModelSerializer,
        I::Model:
            crate::core::Model + crate::sql::DecodeModel + crate::sql::HasPkValue + Send + 'static,
    {
        let children = match self.children {
            None => None,
            Some(any) => match any.downcast_ref::<crate::query::QuerySet<I::Model>>() {
                Some(qs) => Some(qs),
                None => {
                    return PrefetchRun::Checked(Err(format!(
                        "the child queryset is not over `{}`",
                        <I::Model as crate::core::Model>::SCHEMA.name
                    )))
                }
            },
        };
        let Some(load) = self.load else {
            if I::has_strict_nested() {
                return PrefetchRun::Checked(Err(
                    "its serializer has a `nested(strict)` field, which a prefetch never loads"
                        .to_owned(),
                ));
            }
            let checked = crate::sql::check_prefetch_related::<S::Model, I::Model>(relation)
                .map(|()| <I::Model as crate::core::Model>::SCHEMA.table);
            return PrefetchRun::Checked(checked.map_err(|e| e.to_string()));
        };
        let mut qs = children.cloned().unwrap_or_default();
        for scope in (load.scope)(<I::Model as crate::core::Model>::SCHEMA) {
            qs = qs.where_raw(scope);
        }
        PrefetchRun::Load(Box::pin(async move {
            let kids =
                crate::sql::prefetch_related_of(load.models, relation, &qs, load.pool).await?;
            for (s, kids) in load.out.iter_mut().zip(kids) {
                set(s, &kids, load.ctx);
            }
            Ok(())
        }))
    }
}

/// The work [`ModelSerializer::computed_batch`] returns.
#[doc(hidden)]
pub type ComputedBatch<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), crate::sql::ExecError>> + Send + 'a>,
>;

/// A `computed_batch` function's answer as `pk text → value`, so each row
/// finds its own by its key.
#[doc(hidden)]
pub fn computed_by_key<K, T>(
    map: std::collections::HashMap<K, T>,
) -> std::collections::HashMap<String, T>
where
    K: Into<crate::core::SqlValue>,
{
    map.into_iter()
        .map(|(k, v)| (k.into().to_display_string(), v))
        .collect()
}

/// The serializer trait. `#[derive(Serializer)]` implements it.
///
/// The macro writes `from_model` and `writable_fields` for you. The
/// rest have defaults: `to_value` goes through `serde::Serialize`,
/// `many` and `many_to_value` loop over `from_model`, and `validate`
/// does nothing until you override it.
pub trait ModelSerializer: serde::Serialize + Sized {
    /// The [`crate::core::Model`] type this serializer maps from.
    type Model;

    /// Build a serializer from a model.
    ///
    /// Plain and `read_only` fields are cloned from the model.
    /// `write_only` and `skip` fields get their default; set those
    /// yourself afterwards if you need them.
    fn from_model(model: &Self::Model) -> Self;

    /// Turn this instance into JSON. `write_only` fields are left
    /// out.
    fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// [`Self::from_model`] for the caller `ctx`: `method` fields marked
    /// `context` read it, and `requires_perm` fields it lacks get their default.
    fn from_model_in(model: &Self::Model, ctx: &SerializerContext) -> Self {
        let _ = ctx;
        Self::from_model(model)
    }

    /// [`Self::to_value`] for the caller `ctx`: a `requires_perm` field it
    /// lacks is left out, in nested serializers too.
    fn to_value_in(&self, ctx: &SerializerContext) -> Value {
        let _ = ctx;
        self.to_value()
    }

    /// Whether [`Self::from_model_in`] or [`Self::to_value_in`] read the
    /// caller's codenames; a ViewSet reads them only then.
    fn uses_context() -> bool {
        false
    }

    /// Null `out`'s unloaded `nested(strict)` fields, which
    /// [`Self::from_model_in`] defaulted. The macro writes this.
    #[doc(hidden)]
    fn null_unloaded(model: &Self::Model, out: &mut Value) {
        let _ = (model, out);
    }

    /// Whether a field is `nested(strict)`. The macro writes this.
    #[doc(hidden)]
    fn has_strict_nested() -> bool {
        false
    }

    /// `(JSON key, codename)` of each writable `requires_perm` field: a
    /// ViewSet refuses a write sending one without the codename.
    #[doc(hidden)]
    fn write_perms() -> &'static [(&'static str, &'static str)] {
        &[]
    }

    /// The model fields whose FK a field reads, or `None` when a `method`
    /// may read any: which `select_related` joins a ViewSet can leave out.
    #[doc(hidden)]
    fn joined_fields() -> Option<&'static [&'static str]> {
        None
    }

    /// Add each field's column and codename to `out`. The macro writes this;
    /// the default knows the plain fields only.
    #[doc(hidden)]
    fn field_guards(out: &mut FieldGuards) {
        for column in Self::readable_source_fields() {
            out.field(column, None, (true, false));
        }
        let locked = Self::write_perms();
        for (name, column) in Self::writable_fields()
            .iter()
            .zip(Self::writable_source_fields())
        {
            let perm = locked.iter().find(|(n, _)| n == name).map(|(_, p)| *p);
            out.field(column, perm, (false, true));
        }
    }

    /// The JSON shape [`Self::to_value`] gives, for an OpenAPI document. The
    /// macro writes this.
    #[cfg(feature = "openapi")]
    #[doc(hidden)]
    fn shape() -> Option<crate::api::openapi::Schema> {
        None
    }

    /// Fill the `many` field over `relation` from one query. The macro
    /// writes this; `None` for a relation no `many` field renders.
    #[doc(hidden)]
    fn prefetch_many<'a>(relation: &str, batch: PrefetchBatch<'a, Self>) -> Option<PrefetchRun<'a>>
    where
        Self: 'a,
    {
        let _ = (relation, batch);
        None
    }

    /// The `many(writable)` fields. The macro writes this.
    #[doc(hidden)]
    fn link_fields() -> &'static [crate::sql::m2m::LinkField] {
        &[]
    }

    /// The key a `many(writable)` relation links `model` by.
    #[doc(hidden)]
    fn link_owner(model: &Self::Model) -> crate::core::SqlValue {
        let _ = model;
        crate::core::SqlValue::Null
    }

    /// Set the `many(writable)` field a body calls `key`.
    #[doc(hidden)]
    fn fill_link(&mut self, key: &str, keys: Vec<Value>) -> Result<(), serde_json::Error> {
        let _ = (key, keys);
        Ok(())
    }

    /// Whether a field is `computed_batch`. The macro writes this.
    #[doc(hidden)]
    fn has_computed_batch() -> bool {
        false
    }

    /// Fill the `computed_batch` fields of `out`, one call per field for the
    /// whole batch. The macro writes this; `None` when there is none.
    #[doc(hidden)]
    fn computed_batch<'a>(
        models: &'a [Self::Model],
        out: &'a mut [Self],
        ctx: &'a SerializerContext,
        pool: &'a crate::sql::Pool,
    ) -> Option<ComputedBatch<'a>> {
        let _ = (models, out, ctx, pool);
        None
    }

    /// Build one serializer per model.
    fn many(models: &[Self::Model]) -> Vec<Self> {
        models.iter().map(Self::from_model).collect()
    }

    /// Turn a slice of models straight into a JSON array.
    fn many_to_value(models: &[Self::Model]) -> Value {
        Value::Array(
            models
                .iter()
                .map(|m| Self::from_model(m).to_value())
                .collect(),
        )
    }

    /// Field names a create or update request may set. `read_only`
    /// and `skip` fields are not in the list. The ViewSet write path
    /// uses it to filter the incoming JSON.
    fn writable_fields() -> &'static [&'static str];

    /// The same fields, but under their **model** names. A field with
    /// `#[serializer(source = "x")]` appears as `"x"`; any other
    /// appears under its own name.
    ///
    /// The ViewSet write path ignores every model column outside this
    /// set, so a client cannot write a `read_only` or computed field.
    /// The default is [`Self::writable_fields`], which is right when
    /// nothing is renamed; the macro overrides it when something is.
    fn writable_source_fields() -> &'static [&'static str] {
        Self::writable_fields()
    }

    /// The **model** fields the JSON output renders straight from the
    /// model, `source` resolved. `?ordering=` falls back to these, so a
    /// hidden column is not a sort key. The default is empty (fail closed).
    fn readable_source_fields() -> &'static [&'static str] {
        &[]
    }

    /// The JSON keys of [`Self::readable_source_fields`], in the same
    /// order; they differ where `source` or a serde rename applies.
    fn readable_fields() -> &'static [&'static str] {
        Self::readable_source_fields()
    }

    /// `(field, table)` for each `nested`, `many` and `slug` field: the
    /// other table whose rows it renders. A ViewSet refuses one whose
    /// table has a "view" hook. The macro writes this.
    fn related_tables() -> Vec<(&'static str, &'static str)> {
        Vec::new()
    }

    /// Parse a JSON request body for validation. Writable fields are
    /// read by their serializer name; read-only and computed fields
    /// get their default. A type error lands in
    /// [`crate::forms::FormErrors`] under the field's name.
    ///
    /// The macro writes this. The default returns an error, so a
    /// hand-written impl that forgets it fails loudly instead of
    /// skipping validation.
    ///
    /// # Errors
    /// A `FormErrors` naming every field that failed to parse.
    fn from_writable_json(body: &Value) -> Result<Self, crate::forms::FormErrors> {
        let _ = body;
        let mut errors = crate::forms::FormErrors::default();
        errors.add_non_field("from_writable_json not implemented for this serializer");
        Err(errors)
    }

    /// Validate a partial-update body against the `stored` row: field
    /// rules run only on sent fields, the cross-field hook on the merge.
    /// The macro writes this; the default validates `body` alone.
    ///
    /// # Errors
    /// A `FormErrors` naming every field that failed to parse or validate.
    fn validate_patch(stored: &Self::Model, body: &Value) -> Result<(), crate::forms::FormErrors> {
        let _ = stored;
        Self::from_writable_json(body)?.validate()
    }

    /// Whether the serializer has a container `validate_in` check.
    #[doc(hidden)]
    const CHECKS_IN_TX: bool = false;

    /// The `stored` row with the keys of `body` over it, as a PATCH saves it.
    ///
    /// # Errors
    /// A `FormErrors` naming every field that failed to parse.
    #[doc(hidden)]
    fn merged_with(stored: &Self::Model, body: &Value) -> Result<Self, crate::forms::FormErrors> {
        let _ = stored;
        Self::from_writable_json(body)
    }

    /// Run the `validate_in` check in the write's transaction.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[doc(hidden)]
    fn check_in_tx<'a>(
        &'a self,
        ctx: &'a mut ValidateCtx<'_>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<(), crate::api::viewset::HookError>>
                + Send
                + 'a,
        >,
    > {
        let _ = ctx;
        Box::pin(async { Ok(()) })
    }

    /// Run the serializer's validators. The macro overrides this when
    /// the serializer declares any `validate = "..."`, on a field or
    /// on the container. By default it does nothing.
    ///
    /// # Errors
    /// A [`crate::forms::FormErrors`] holding every failed rule.
    fn validate(&self) -> Result<(), crate::forms::FormErrors> {
        Ok(())
    }
}

/// Check, before a save, that a row does not collide with an
/// existing one on any of the model's `unique_together` constraints.
///
/// Returns `Ok(())` when nothing collides, or a `FormErrors` with one
/// non-field error per clashing constraint.
///
/// ## Usage
///
/// ```ignore
/// use std::collections::HashMap;
/// use rustango::core::SqlValue;
/// use rustango::api::serializer::check_unique_together;
///
/// let mut values: HashMap<&'static str, SqlValue> = HashMap::new();
/// values.insert("org_id", SqlValue::I64(self.org_id));
/// values.insert("user_id", SqlValue::I64(self.user_id));
/// check_unique_together(Membership::SCHEMA, &values, None, &pool).await?;
/// ```
///
/// On an update, pass `exclude_pk = Some(&pk)` so the row being
/// edited does not collide with itself. Pass `None` on an insert.
/// `executor` is a `&Pool`, or an open `&mut PoolTx` to check inside
/// the write's transaction.
///
/// Partial unique indexes are skipped, because whether they conflict
/// depends on a predicate this function does not evaluate.
///
/// # Errors
/// A failed query returns `Err` rather than reporting "no
/// collision".
pub async fn check_unique_together<E: crate::sql::ReusableExecutor>(
    schema: &'static crate::core::ModelSchema,
    values: &std::collections::HashMap<&'static str, crate::core::SqlValue>,
    exclude_pk: Option<&crate::core::SqlValue>,
    mut executor: E,
) -> Result<(), crate::forms::FormErrors> {
    use crate::core::{Filter, Op, SqlValue};
    use futures_util::FutureExt as _;

    let mut errors = crate::forms::FormErrors::default();

    for index in schema.indexes {
        // Only multi-column unique indexes. A single-column UNIQUE is
        // the field's own `unique` attribute, which the INSERT
        // catches. Partial unique indexes need predicate evaluation,
        // which this layer does not do.
        if !index.unique || index.columns.len() < 2 || index.where_clause.is_some() {
            continue;
        }

        // Build a WHERE of ANDed equalities. If a column has no
        // value, skip the whole constraint: a partly bound set cannot
        // be checked for a collision.
        let mut predicates: Vec<Filter> = Vec::with_capacity(index.columns.len());
        let mut all_bound = true;
        for col in index.columns {
            // A NULL never collides in a unique index, and `= None` now
            // matches NULLs (#2413), so it skips the check like an unbound one.
            let Some(val) = values.get(*col).filter(|v| !matches!(v, SqlValue::Null)) else {
                all_bound = false;
                break;
            };
            predicates.push(Filter {
                column: col,
                op: Op::Eq,
                value: val.clone(),
            });
        }
        if !all_bound {
            continue;
        }

        // On an update, exclude the row being edited.
        if let (Some(pk_field), Some(pk_value)) = (schema.primary_key(), exclude_pk) {
            predicates.push(Filter {
                column: pk_field.column,
                op: Op::Ne,
                value: pk_value.clone(),
            });
        }

        // Through the ORM: a raw `SELECT 1` decoded as i64 failed on PG's INT4 (#1872).
        let select =
            crate::core::SelectQuery::new(schema).where_clause(crate::core::WhereExpr::And(
                predicates
                    .into_iter()
                    .map(crate::core::WhereExpr::Predicate)
                    .collect(),
            ));
        // Boxed: an `E::Exec` held across the `.await` would make the future not `Send`.
        let hits =
            crate::sql::count_rows_on(executor.again(), &crate::core::CountQuery::exists(select))
                .boxed()
                .await
                .map_err(|e| {
                    let mut errs = crate::forms::FormErrors::default();
                    errs.add_non_field(format!("unique_together check failed: {e}"));
                    errs
                })?;
        if hits > 0 {
            errors.add_non_field(format!(
                "The fields {} must be unique together.",
                index.columns.join(", "),
            ));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

// Helpers for hyperlinked output. A normal serializer emits keys such
// as `{"id": 42, "author_id": 7}`; a hyperlinked one emits
// `{"url": "/api/posts/42", "author_url": "/api/users/7"}`. You
// could do this with `#[serializer(method = "url")]` and a hand-
// written function, but these two cover the common case by filling
// in `{pk}` in a URL template.

/// Replace every `{pk}` in `template` with the primary key, encoded
/// as one path segment.
///
/// Numbers print as numbers, and strings and UUIDs print as
/// themselves. Anything else falls back to its debug form, which is
/// rare: almost every key is an integer, a UUID or a string.
///
/// ```
/// use rustango::core::SqlValue;
/// let url = rustango::api::serializer::hyperlink_url("/api/posts/{pk}", &SqlValue::I64(42));
/// assert_eq!(url, "/api/posts/42");
/// ```
#[must_use]
pub fn hyperlink_url(template: &str, pk: &crate::core::SqlValue) -> String {
    crate::http::url_codec::fill_pk_segment(template, &render_pk(pk))
}

/// Add a `url` field, built from the primary key, and one
/// `<fk>_url` field per named FK template, to a serializer's JSON.
///
/// ```ignore
/// use rustango::api::serializer::{hyperlinked_to_value, Serializer};
/// use std::collections::HashMap;
///
/// let post = Post::objects().get_by_pk_pool(&pool, &42).await?;
/// let ser = PostSerializer::from_model(&post);
/// let base = ser.to_value();
///
/// let mut fk_templates = HashMap::new();
/// fk_templates.insert("author_id", "/api/users/{pk}");
///
/// let hyperlinked = hyperlinked_to_value(
///     base,
///     "/api/posts/{pk}",
///     "id",                  // pk field name on the serializer output
///     &fk_templates,
/// );
/// // {"url": "/api/posts/42", "author_id_url": "/api/users/7", ...}
/// ```
///
/// What it does:
///
/// - Adds `url`, by putting `base[pk_field]` into `self_template`.
/// - For each `(fk_field, template)`, adds a `<fk_field>_url` key.
///   A missing or null FK gives a null URL.
/// - Keeps the original `id` and `<fk>_id` keys. Remove them
///   afterwards if you do not want them.
///
/// # Panics
/// When `base` is not a JSON object. A serializer's `to_value`
/// always returns one.
#[must_use]
pub fn hyperlinked_to_value(
    mut base: serde_json::Value,
    self_template: &str,
    pk_field: &str,
    fk_templates: &std::collections::HashMap<&str, &str>,
) -> serde_json::Value {
    let obj = base
        .as_object_mut()
        .expect("hyperlinked_to_value: base must be a JSON object");

    // The object's own URL, from base[pk_field].
    if let Some(pk_val) = obj.get(pk_field) {
        let url = crate::http::url_codec::fill_pk_segment(self_template, &render_pk_json(pk_val));
        obj.insert("url".into(), serde_json::Value::String(url));
    }

    // One `<field>_url` per template. A missing or null FK gives a
    // null URL.
    for (fk_field, template) in fk_templates {
        let url_key = format!("{fk_field}_url");
        match obj.get(*fk_field) {
            Some(v) if !v.is_null() => {
                let url = crate::http::url_codec::fill_pk_segment(template, &render_pk_json(v));
                obj.insert(url_key, serde_json::Value::String(url));
            }
            _ => {
                obj.insert(url_key, serde_json::Value::Null);
            }
        }
    }

    base
}

fn render_pk(pk: &crate::core::SqlValue) -> String {
    use crate::core::SqlValue;
    match pk {
        SqlValue::I16(v) => v.to_string(),
        SqlValue::I32(v) => v.to_string(),
        SqlValue::I64(v) => v.to_string(),
        SqlValue::F32(v) => v.to_string(),
        SqlValue::F64(v) => v.to_string(),
        SqlValue::String(s) => s.clone(),
        SqlValue::Uuid(u) => u.to_string(),
        // The other variants are not realistic primary keys. Use the
        // debug form, so the URL is at least not empty.
        other => format!("{other:?}"),
    }
}

fn render_pk_json(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod hyperlinked_tests {
    use super::*;

    #[test]
    fn hyperlink_url_substitutes_i64_pk() {
        let url = hyperlink_url("/api/posts/{pk}", &crate::core::SqlValue::I64(42));
        assert_eq!(url, "/api/posts/42");
    }

    #[test]
    fn hyperlink_url_substitutes_string_pk() {
        let url = hyperlink_url(
            "/users/{pk}",
            &crate::core::SqlValue::String("alice".into()),
        );
        assert_eq!(url, "/users/alice");
    }

    #[test]
    fn hyperlink_urls_encode_a_string_pk_as_one_segment() {
        let pk = crate::core::SqlValue::String("a/../admin".into());
        assert_eq!(hyperlink_url("/u/{pk}", &pk), "/u/a%2F..%2Fadmin");
        let mut fks = std::collections::HashMap::new();
        fks.insert("tag", "/t/{pk}");
        let out = hyperlinked_to_value(
            serde_json::json!({"id": "x?y=1", "tag": "é #"}),
            "/u/{pk}",
            "id",
            &fks,
        );
        assert_eq!(out["url"], "/u/x%3Fy%3D1");
        assert_eq!(out["tag_url"], "/t/%C3%A9%20%23");
    }

    #[test]
    fn hyperlink_url_substitutes_every_occurrence() {
        let url = hyperlink_url("/posts/{pk}/comments/{pk}", &crate::core::SqlValue::I64(7));
        assert_eq!(url, "/posts/7/comments/7");
    }

    #[test]
    fn hyperlinked_to_value_adds_url_field_for_self() {
        let base = serde_json::json!({"id": 42, "title": "Hi"});
        let out = hyperlinked_to_value(
            base,
            "/api/posts/{pk}",
            "id",
            &std::collections::HashMap::new(),
        );
        assert_eq!(out["url"], "/api/posts/42");
        // The original fields stay.
        assert_eq!(out["id"], 42);
        assert_eq!(out["title"], "Hi");
    }

    #[test]
    fn hyperlinked_to_value_adds_fk_url_keys() {
        let base = serde_json::json!({
            "id": 1,
            "title": "Hi",
            "author_id": 7,
            "section_id": serde_json::Value::Null,
        });
        let mut fks: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        fks.insert("author_id", "/users/{pk}");
        fks.insert("section_id", "/sections/{pk}");
        let out = hyperlinked_to_value(base, "/posts/{pk}", "id", &fks);
        assert_eq!(out["author_id_url"], "/users/7");
        // Null FK → null URL.
        assert!(out["section_id_url"].is_null());
    }

    #[test]
    fn hyperlinked_to_value_handles_missing_pk_key_gracefully() {
        // No `id` in the input means no `url` in the output, and no
        // panic.
        let base = serde_json::json!({"title": "Hi"});
        let out = hyperlinked_to_value(
            base,
            "/api/posts/{pk}",
            "id",
            &std::collections::HashMap::new(),
        );
        assert_eq!(out.get("url"), None);
    }

    #[test]
    fn hyperlinked_to_value_supports_string_pk() {
        let base = serde_json::json!({"slug": "hello", "title": "Hello"});
        let out = hyperlinked_to_value(
            base,
            "/posts/{pk}",
            "slug",
            &std::collections::HashMap::new(),
        );
        assert_eq!(out["url"], "/posts/hello");
    }
}
