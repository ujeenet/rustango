//! `#[derive(Serializer)]`.

use crate::rustango_root;
use crate::util::parse::{ident_from_name, ident_name, ident_value};
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{Data, DeriveInput, Fields, LitStr};

pub(crate) struct SerializerContainerAttrs {
    model: syn::Path,
    /// `#[serializer(validate = "fn_name")]` on the struct — the
    /// cross-field validation hook. The named inherent method
    /// must take `&self` and return
    /// `Result<(), rustango::forms::FormErrors>`. The macro-emitted
    /// `validate()` runs every per-field validator first; then calls
    /// the cross-field method if declared; aggregates all errors into
    /// one `FormErrors`.
    cross_validate: Option<syn::Ident>,
    /// `#[serializer(validate_in = "fn")]`: an async check in the write's transaction.
    validate_in: Option<syn::Ident>,
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // one flag per attribute key
pub(crate) struct SerializerFieldAttrs {
    read_only: bool,
    write_only: bool,
    source: Option<String>,
    skip: bool,
    /// `#[serializer(method = "fn_name")]` — computed field. The macro
    /// emits a `from_model` initializer that calls
    /// `Self::fn_name(&model)` and stores the return value.
    method: Option<syn::Ident>,
    /// `#[serializer(validate = "fn_name")]` — per-field validator
    /// callable run by `Self::validate(&self)`. Must return
    /// `Result<(), String>`. Errors land in `FormErrors` keyed by
    /// the field name.
    validate: Option<syn::Ident>,
    /// `#[serializer(nested)]` on a field whose type is another
    /// `Serializer` — the macro emits `from_model` initializer that
    /// reads the parent via `model.<source>.value()` then calls the
    /// child serializer's `from_model(parent)`. When the FK is
    /// unloaded the field falls back to `Default::default()` (does
    /// NOT panic) so a missing prefetch in prod degrades gracefully.
    /// Source field on the model defaults to the field name; override
    /// with `source = "..."`. Combine with `strict` to keep the
    /// panic-on-unloaded behavior for tests.
    nested: bool,
    /// `#[serializer(nested, strict)]` — opt into
    /// strict behavior: `from_model` panics when the FK isn't loaded; a
    /// ViewSet renders it `null` instead. Useful in
    /// test code where forgetting `select_related` must trip a hard
    /// failure rather than render a blank nested object.
    nested_strict: bool,
    /// `#[serializer(many = TagSerializer)]` — declare the field as
    /// a list of nested serializers. Field type must be `Vec<S>`
    /// where `S` is the inner serializer. The macro initializes the
    /// field to `Vec::new()` in `from_model` and emits a typed
    /// `set_<field>(&mut self, models: &[<S::Model>])` helper that
    /// maps each model row through `S::from_model`. Auto-load isn't
    /// possible (the M2M / one-to-many accessor is async); callers
    /// fetch the children + call the setter post-from_model.
    many: Option<syn::Type>,
    /// `#[serializer(slug = "name")]` — render a relation as one of
    /// its fields.
    /// Source field on the model must be a `ForeignKey<T>`; the
    /// macro emits `from_model` glue that walks
    /// `model.<source>.value()?.<slug>` and clones it. Field type on
    /// the serializer is typically `String` (whatever type the slug
    /// column has). When the FK is unloaded the field falls back to
    /// `Default::default()`, same graceful-degrade contract as
    /// `nested`. Source defaults to the field name; override with
    /// `source = "..."`.
    slug: Option<syn::Ident>,
    /// `#[serializer(max_length = N)]` — caps
    /// the character count of a string field on write. Overrides the
    /// model's `max_length`; when absent the model value is inherited.
    max_length: Option<u64>,
    /// `#[serializer(min_length = N)]` — minimum character count.
    /// Serializer-only (the model has no `min_length` column).
    min_length: Option<u64>,
    /// `#[serializer(min = N)]` — inclusive
    /// integer lower bound; overrides the model's `min` when given.
    min: Option<i64>,
    /// `#[serializer(max = N)]` — inclusive
    /// integer upper bound; overrides the model's `max` when given.
    max: Option<i64>,
    /// `#[serializer(requires_perm = "codename")]` — left out of
    /// `to_value_in` output, and defaulted by `from_model_in`, for a
    /// caller without the codename; a ViewSet write sending it is a 403.
    requires_perm: Option<String>,
    /// `#[serializer(method = "fn", context)]` — the method also takes
    /// the caller: `fn(model: &T, ctx: &SerializerContext)`.
    context: bool,
    /// `#[serializer(computed_batch = "fn")]`: one async call fills the
    /// field for every row a ViewSet renders at once.
    computed_batch: Option<syn::Ident>,
    /// `#[serializer(many(writable))]` on a `Vec` of keys: the linked rows
    /// of an m2m relation, stored with the row by a ViewSet.
    links: bool,
}

impl SerializerFieldAttrs {
    /// Computed, not read from a column: `method` or `computed_batch`.
    fn computed(&self) -> bool {
        self.method.is_some() || self.computed_batch.is_some()
    }
}

pub(crate) fn parse_serializer_container_attrs(
    input: &DeriveInput,
) -> syn::Result<SerializerContainerAttrs> {
    let mut model: Option<syn::Path> = None;
    let mut cross_validate: Option<syn::Ident> = None;
    let mut validate_in: Option<syn::Ident> = None;
    for attr in &input.attrs {
        if !attr.path().is_ident("serializer") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("model") {
                let _eq: syn::Token![=] = meta.input.parse()?;
                model = Some(meta.input.parse()?);
                return Ok(());
            }
            if meta.path.is_ident("validate") {
                // Container-level `validate = "fn_name"` for
                // cross-field validation. Field-level
                // `#[serializer(validate = "...")]` on a field is
                // parsed separately in `parse_serializer_field_attrs`.
                cross_validate = Some(ident_value(&meta)?);
                return Ok(());
            }
            if meta.path.is_ident("validate_in") {
                validate_in = Some(ident_value(&meta)?);
                return Ok(());
            }
            Err(meta.error(
                "unknown serializer container attribute \
                 (supported: `model`, `validate`, `validate_in`)",
            ))
        })?;
    }
    let model = model.ok_or_else(|| {
        syn::Error::new_spanned(
            &input.ident,
            "`#[serializer(model = SomeModel)]` is required",
        )
    })?;
    Ok(SerializerContainerAttrs {
        model,
        cross_validate,
        validate_in,
    })
}

/// The `#[serde(...)]` keys the Serializer derive honours. Its own
/// `Serialize` impl would otherwise drop them silently.
#[derive(Default)]
pub(crate) struct SerdeWireAttrs {
    rename_ser: Option<String>,
    rename_de: Option<String>,
    skip_ser: bool,
    skip_de: bool,
    skip_ser_if: Option<syn::ExprPath>,
}

/// A serde `rename_all` rule, applied to a `snake_case` field name.
#[derive(Clone, Copy)]
pub(crate) enum SerdeRenameRule {
    Lower,
    Upper,
    Pascal,
    Camel,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl SerdeRenameRule {
    fn parse(s: &LitStr) -> syn::Result<Self> {
        Ok(match s.value().as_str() {
            "lowercase" | "snake_case" => Self::Lower,
            "UPPERCASE" => Self::Upper,
            "PascalCase" => Self::Pascal,
            "camelCase" => Self::Camel,
            "SCREAMING_SNAKE_CASE" => Self::ScreamingSnake,
            "kebab-case" => Self::Kebab,
            "SCREAMING-KEBAB-CASE" => Self::ScreamingKebab,
            _ => {
                return Err(syn::Error::new_spanned(
                    s,
                    "unknown serde `rename_all` rule",
                ));
            }
        })
    }

    /// Same output as serde's own field renaming.
    fn apply(self, field: &str) -> String {
        match self {
            Self::Lower => field.to_owned(),
            Self::Upper | Self::ScreamingSnake => field.to_ascii_uppercase(),
            Self::Pascal | Self::Camel => {
                let mut out = String::new();
                let mut cap = matches!(self, Self::Pascal);
                for ch in field.chars() {
                    if ch == '_' {
                        cap = !out.is_empty() || matches!(self, Self::Pascal);
                    } else if cap {
                        out.push(ch.to_ascii_uppercase());
                        cap = false;
                    } else {
                        out.push(ch);
                    }
                }
                out
            }
            Self::Kebab => field.replace('_', "-"),
            Self::ScreamingKebab => field.to_ascii_uppercase().replace('_', "-"),
        }
    }
}

/// Consume the value of a `serde` key the derive does not act on.
pub(crate) fn skip_serde_meta_value(meta: &syn::meta::ParseNestedMeta) -> syn::Result<()> {
    if meta.input.peek(syn::Token![=]) {
        let _: syn::Expr = meta.value()?.parse()?;
    } else if meta.input.peek(syn::token::Paren) {
        let _: proc_macro2::Group = meta.input.parse()?;
    }
    Ok(())
}

/// `rename = "x"` or `rename(serialize = "a", deserialize = "b")`.
pub(crate) fn parse_serde_rename(
    meta: &syn::meta::ParseNestedMeta,
    mut set: impl FnMut(bool, LitStr) -> syn::Result<()>,
) -> syn::Result<()> {
    if meta.input.peek(syn::Token![=]) {
        let s: LitStr = meta.value()?.parse()?;
        set(true, s.clone())?;
        return set(false, s);
    }
    meta.parse_nested_meta(|inner| {
        let is_ser = inner.path.is_ident("serialize");
        if !is_ser && !inner.path.is_ident("deserialize") {
            return Err(inner.error("expected `serialize` or `deserialize`"));
        }
        set(is_ser, inner.value()?.parse()?)
    })
}

/// Container `rename_all` rules: (serialize, deserialize).
pub(crate) fn parse_serde_container_rules(
    input: &DeriveInput,
) -> syn::Result<(Option<SerdeRenameRule>, Option<SerdeRenameRule>)> {
    let (mut ser, mut de) = (None, None);
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename_all") {
                return parse_serde_rename(&meta, |is_ser, s| {
                    let rule = Some(SerdeRenameRule::parse(&s)?);
                    if is_ser {
                        ser = rule;
                    } else {
                        de = rule;
                    }
                    Ok(())
                });
            }
            skip_serde_meta_value(&meta)
        })?;
    }
    Ok((ser, de))
}

pub(crate) fn parse_serde_field_attrs(field: &syn::Field) -> syn::Result<SerdeWireAttrs> {
    let mut out = SerdeWireAttrs::default();
    for attr in field.attrs.iter().filter(|a| a.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                return parse_serde_rename(&meta, |is_ser, s| {
                    if is_ser {
                        out.rename_ser = Some(s.value());
                    } else {
                        out.rename_de = Some(s.value());
                    }
                    Ok(())
                });
            }
            if meta.path.is_ident("skip") {
                out.skip_ser = true;
                out.skip_de = true;
                return Ok(());
            }
            if meta.path.is_ident("skip_serializing") {
                out.skip_ser = true;
                return Ok(());
            }
            if meta.path.is_ident("skip_deserializing") {
                out.skip_de = true;
                return Ok(());
            }
            if meta.path.is_ident("skip_serializing_if") {
                let s: LitStr = meta.value()?.parse()?;
                out.skip_ser_if = Some(s.parse()?);
                return Ok(());
            }
            skip_serde_meta_value(&meta)
        })?;
    }
    Ok(out)
}

pub(crate) fn parse_serializer_field_attrs(
    field: &syn::Field,
) -> syn::Result<SerializerFieldAttrs> {
    let mut out = SerializerFieldAttrs::default();
    for attr in &field.attrs {
        if !attr.path().is_ident("serializer") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("read_only") {
                out.read_only = true;
                return Ok(());
            }
            if meta.path.is_ident("write_only") {
                out.write_only = true;
                return Ok(());
            }
            if meta.path.is_ident("skip") {
                out.skip = true;
                return Ok(());
            }
            if meta.path.is_ident("source") {
                out.source = Some(ident_name(&ident_value(&meta)?));
                return Ok(());
            }
            if meta.path.is_ident("method") {
                out.method = Some(ident_value(&meta)?);
                return Ok(());
            }
            if meta.path.is_ident("validate") {
                out.validate = Some(ident_value(&meta)?);
                return Ok(());
            }
            if meta.path.is_ident("many") && meta.input.peek(syn::token::Paren) {
                return meta.parse_nested_meta(|inner| {
                    if inner.path.is_ident("writable") {
                        out.links = true;
                        return Ok(());
                    }
                    Err(inner.error("unknown many argument (supported: `writable`)"))
                });
            }
            if meta.path.is_ident("many") {
                let _eq: syn::Token![=] = meta.input.parse()?;
                out.many = Some(meta.input.parse()?);
                return Ok(());
            }
            if meta.path.is_ident("nested") {
                out.nested = true;
                // Optional strict flag inside parentheses:
                //   #[serializer(nested(strict))]
                if meta.input.peek(syn::token::Paren) {
                    meta.parse_nested_meta(|inner| {
                        if inner.path.is_ident("strict") {
                            out.nested_strict = true;
                            return Ok(());
                        }
                        Err(inner.error("unknown nested sub-attribute (supported: `strict`)"))
                    })?;
                }
                return Ok(());
            }
            if meta.path.is_ident("slug") {
                out.slug = Some(ident_value(&meta)?);
                return Ok(());
            }
            if meta.path.is_ident("max_length") {
                let lit: syn::LitInt = meta.value()?.parse()?;
                out.max_length = Some(lit.base10_parse::<u64>()?);
                return Ok(());
            }
            if meta.path.is_ident("min_length") {
                let lit: syn::LitInt = meta.value()?.parse()?;
                out.min_length = Some(lit.base10_parse::<u64>()?);
                return Ok(());
            }
            if meta.path.is_ident("min") {
                let lit: syn::LitInt = meta.value()?.parse()?;
                out.min = Some(lit.base10_parse::<i64>()?);
                return Ok(());
            }
            if meta.path.is_ident("max") {
                let lit: syn::LitInt = meta.value()?.parse()?;
                out.max = Some(lit.base10_parse::<i64>()?);
                return Ok(());
            }
            if meta.path.is_ident("requires_perm") {
                let s: LitStr = meta.value()?.parse()?;
                out.requires_perm = Some(s.value());
                return Ok(());
            }
            if meta.path.is_ident("context") {
                out.context = true;
                return Ok(());
            }
            if meta.path.is_ident("computed_batch") {
                out.computed_batch = Some(ident_value(&meta)?);
                return Ok(());
            }
            Err(meta.error(
                "unknown serializer field attribute (supported: \
                 `read_only`, `write_only`, `source`, `skip`, `method`, \
                 `validate`, `nested`, `many`, `slug`, `max_length`, \
                 `min_length`, `min`, `max`, `requires_perm`, `context`, \
                 `computed_batch`, `many(writable)`)",
            ))
        })?;
    }
    // Validate: read_only + write_only is nonsensical
    if out.read_only && out.write_only {
        return Err(syn::Error::new_spanned(
            field,
            "a field cannot be both `read_only` and `write_only`",
        ));
    }
    if out.method.is_some() && out.source.is_some() {
        return Err(syn::Error::new_spanned(
            field,
            "`method` and `source` are mutually exclusive — `method` computes \
             the value from a method, `source` reads it from a different model field",
        ));
    }
    if out.context && out.method.is_none() {
        return Err(syn::Error::new_spanned(
            field,
            "`context` goes with `method`: it passes the caller to that method",
        ));
    }
    if out.requires_perm.is_some() && out.write_only {
        return Err(syn::Error::new_spanned(
            field,
            "`requires_perm` hides an output field; a `write_only` field has no output",
        ));
    }
    if out.computed_batch.is_some()
        && (out.method.is_some()
            || out.source.is_some()
            || out.nested
            || out.many.is_some()
            || out.slug.is_some()
            || out.write_only)
    {
        return Err(syn::Error::new_spanned(
            field,
            "`computed_batch` fills the field on its own; drop `method`, `source`, \
             `nested`, `many`, `slug` and `write_only`",
        ));
    }
    if out.links
        && (out.computed()
            || out.nested
            || out.many.is_some()
            || out.slug.is_some()
            || out.read_only
            || out.skip
            || out.validate.is_some()
            || out.max_length.is_some()
            || out.min_length.is_some()
            || out.min.is_some()
            || out.max.is_some())
    {
        return Err(syn::Error::new_spanned(
            field,
            "`many(writable)` holds related keys; only `source`, `requires_perm` and \
             `write_only` go with it",
        ));
    }
    if out.slug.is_some() && (out.method.is_some() || out.nested || out.many.is_some()) {
        return Err(syn::Error::new_spanned(
            field,
            "`slug` is mutually exclusive with `method`, `nested`, and `many` \
             — pick one strategy for populating the field",
        ));
    }
    Ok(out)
}

#[allow(clippy::items_after_statements, clippy::similar_names)] // the local `FieldInfo` sits by its first use
pub(crate) fn expand_serializer(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let root = rustango_root();
    let struct_name = &input.ident;
    let struct_name_lit = struct_name.to_string();

    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            struct_name,
            "Serializer can only be derived on structs",
        ));
    };
    let Fields::Named(named) = &data.fields else {
        return Err(syn::Error::new_spanned(
            struct_name,
            "Serializer requires a struct with named fields",
        ));
    };

    let container = parse_serializer_container_attrs(input)?;
    let model_path = &container.model;

    // Classify each field. `ty` is only consumed by the
    // `#[cfg(feature = "openapi")]` block below, but we always
    // capture it to keep the field-info build a single pass.
    #[allow(dead_code)]
    struct FieldInfo {
        ident: syn::Ident,
        ty: syn::Type,
        attrs: SerializerFieldAttrs,
        serde: SerdeWireAttrs,
        /// JSON key in the output / in a request body.
        ser_name: String,
        de_name: String,
    }
    let (ser_rule, de_rule) = parse_serde_container_rules(input)?;
    let mut fields_info: Vec<FieldInfo> = Vec::new();
    for field in &named.named {
        let ident = field.ident.clone().expect("named field has ident");
        let attrs = parse_serializer_field_attrs(field)?;
        let serde = parse_serde_field_attrs(field)?;
        let name = ident_name(&ident);
        let wire = |rename: &Option<String>, rule: Option<SerdeRenameRule>| {
            rename
                .clone()
                .unwrap_or_else(|| rule.map_or_else(|| name.clone(), |r| r.apply(&name)))
        };
        fields_info.push(FieldInfo {
            ser_name: wire(&serde.rename_ser, ser_rule),
            de_name: wire(&serde.rename_de, de_rule),
            ident,
            ty: field.ty.clone(),
            attrs,
            serde,
        });
    }

    // Generate from_model body: struct literal with each field assigned.
    // `in_ctx`: the `from_model_in` twin, which hands `__ctx` down.
    // `strict_panics`: only plain `from_model` panics on an unloaded
    // `nested(strict)`; request and PATCH paths must not.
    let root_ref = &root;
    let from_model_fields = |in_ctx: bool, strict_panics: bool| {
        fields_info.iter().map(move |fi| {
        let root = root_ref;
        let ident = &fi.ident;
        if let Some(_inner) = &fi.attrs.many {
            // Many — collection field. Initialize empty; caller
            // populates via the macro-emitted set_<field> helper
            // after fetching the M2M children.
            quote! { #ident: ::std::vec::Vec::new() }
        } else if let Some(method_ident) = &fi.attrs.method {
            // SerializerMethodField: call Self::<method>(&model) to
            // compute the value. Method signature must be
            // `fn <method>(model: &T) -> <field type>`.
            if fi.attrs.context {
                let ctx = if in_ctx {
                    quote!(__ctx)
                } else {
                    quote!(&#root::__rt::serializer::SerializerContext::anonymous())
                };
                quote! { #ident: Self::#method_ident(model, #ctx) }
            } else {
                quote! { #ident: Self::#method_ident(model) }
            }
        } else if let Some(slug_ident) = &fi.attrs.slug {
            // SlugRelatedField. Source defaults to the field
            // name on this struct; override via `source = "..."`. The
            // source field on the model is expected to be a
            // `ForeignKey<T>`; the slug field on the parent is named
            // by the attribute value. When the FK is unloaded the
            // field falls back to `Default::default()` — same
            // graceful-degrade contract as `nested`; a NULL
            // `Option<ForeignKey>` renders `None`.
            let src_name = fi
                .attrs
                .source
                .as_deref()
                .unwrap_or(&ident_name(&fi.ident))
                .to_owned();
            let src_ident = ident_from_name(&src_name, ident.span());
            quote! {
                #ident: #root::__rt::serializer::LoadedRelation::render(
                    &model.#src_ident,
                    |__loaded| ::core::clone::Clone::clone(&__loaded.#slug_ident),
                    ::core::default::Default::default,
                )
            }
        } else if fi.attrs.nested {
            // Nested serializer. Source defaults to the field name on
            // this struct; override via `source = "..."`. The source
            // field on the model is a `ForeignKey<T>` or
            // `Option<ForeignKey<T>>`, read through `LoadedRelation`.
            //
            // Behavior matrix (tweakable per-field):
            //   * FK loaded   → nested object materializes via
            //                   ChildSerializer::from_model(parent).
            //   * FK unloaded → fall back to ChildSerializer::default()
            //                   (so prod doesn't crash on a missing
            //                   prefetch — just renders a blank nested
            //                   object). Add `#[serializer(nested(
            //                   strict))]` to keep the
            //                   panic-on-unloaded behavior for tests
            //                   that want hard guardrails.
            //   * NULL `Option<ForeignKey>` → `None` in an `Option<Child>`
            //                   field (JSON null), strict or not.
            let src_name = fi.attrs.source.as_deref().unwrap_or(&ident_name(&fi.ident)).to_owned();
            let src_ident = ident_from_name(&src_name, ident.span());
            let unloaded = if fi.attrs.nested_strict && strict_panics {
                let panic_msg = format!(
                    "nested(strict) serializer for `{ident}` requires `model.{src_name}` to be loaded — \
                     call .get(&pool).await? or .select_related(\"{src_name}\") on the model first",
                );
                quote! { || ::core::panic!("{}", #panic_msg) }
            } else {
                quote! { ::core::default::Default::default }
            };
            let child = if in_ctx {
                quote!(#root::__rt::serializer::ModelSerializer::from_model_in(__loaded, __ctx))
            } else {
                quote!(#root::__rt::serializer::ModelSerializer::from_model(__loaded))
            };
            quote! {
                #ident: #root::__rt::serializer::LoadedRelation::render(
                    &model.#src_ident,
                    |__loaded| #child,
                    #unloaded,
                )
            }
        } else if fi.attrs.write_only
            || fi.attrs.skip
            || fi.attrs.links
            || fi.attrs.computed_batch.is_some()
        {
            // Not read from model — use default
            quote! { #ident: ::core::default::Default::default() }
        } else if let Some(src) = &fi.attrs.source {
            let src_ident = ident_from_name(src, ident.span());
            quote! { #ident: ::core::clone::Clone::clone(&model.#src_ident) }
        } else {
            quote! { #ident: ::core::clone::Clone::clone(&model.#ident) }
        }
    })
    };

    // is_writable predicate (also used by writable_lits /
    // writable_source_lits below).
    let is_writable = |fi: &&FieldInfo| {
        !fi.attrs.read_only
            && !fi.attrs.skip
            && !fi.serde.skip_de
            && !fi.attrs.links
            && !fi.attrs.computed()
            && !fi.attrs.nested
            && fi.attrs.many.is_none()
            && fi.attrs.slug.is_none()
    };

    // Declarative field constraints: one block
    // per writable field, run inside `validate()`. Each resolves its
    // bounds as the serializer attr when given (`#[serializer(max_length
    // = N)]`), else the model's `FieldSchema` (`max_length` / `min` /
    // `max` / `choices`), then dispatches on the field's JSON value via
    // `forms::validators::check_value` (string → length/choices, integer
    // → min/max).
    let opt_usize = |v: Option<u64>| match v {
        Some(n) => {
            #[allow(clippy::cast_possible_truncation)] // a length bound, emitted as usize
            let n = n as usize;
            quote!(::core::option::Option::Some(#n))
        }
        None => quote!(::core::option::Option::None),
    };
    #[cfg(feature = "openapi")]
    let opt_u64 = |v: Option<u64>| match v {
        Some(n) => quote!(::core::option::Option::Some(#n)),
        None => quote!(::core::option::Option::None),
    };
    let opt_i64 = |v: Option<i64>| match v {
        Some(n) => quote!(::core::option::Option::Some(#n)),
        None => quote!(::core::option::Option::None),
    };
    let constraint_blocks: Vec<_> = fields_info
        .iter()
        .filter(is_writable)
        .map(|fi| {
            let ident = &fi.ident;
            let fname = &fi.de_name;
            let mname = fi
                .attrs
                .source
                .clone()
                .unwrap_or_else(|| ident_name(&fi.ident));
            let attr_max_len = opt_usize(fi.attrs.max_length);
            let attr_min_len = opt_usize(fi.attrs.min_length);
            let attr_min = opt_i64(fi.attrs.min);
            let attr_max = opt_i64(fi.attrs.max);
            // A bound the field's type cannot take is a compile error, not a no-op.
            let ty = &fi.ty;
            let len_check = (fi.attrs.max_length.is_some() || fi.attrs.min_length.is_some())
                .then(|| quote! { #root::__rt::forms::validators::assert_length_bounded::<#ty>(); });
            let num_check = (fi.attrs.min.is_some() || fi.attrs.max.is_some())
                .then(|| quote! { #root::__rt::forms::validators::assert_number_bounded::<#ty>(); });
            quote! {
                #len_check
                #num_check
                if __sent(#fname) {
                    let __sf = <#model_path as #root::__rt::core::Model>::SCHEMA.field(#mname);
                    let __max_length: ::core::option::Option<usize> = #attr_max_len
                        .or_else(|| __sf.and_then(|__f| __f.max_length).map(|__n| __n as usize));
                    let __min_length: ::core::option::Option<usize> = #attr_min_len;
                    let __min: ::core::option::Option<i64> =
                        #attr_min.or_else(|| __sf.and_then(|__f| __f.min));
                    let __max: ::core::option::Option<i64> =
                        #attr_max.or_else(|| __sf.and_then(|__f| __f.max));
                    let __choices = __sf.and_then(|__f| __f.choices);
                    let __v = #root::__rt::serde_json::to_value(&self.#ident)
                        .unwrap_or(#root::__rt::serde_json::Value::Null);
                    #root::__rt::forms::validators::check_value(
                        #fname, &__v, __max_length, __min_length, __min, __max, __choices,
                        &mut __errors,
                    );
                    #root::__rt::forms::validators::check_model_rules(#fname, &__v, __sf, &mut __errors);
                }
            }
        })
        .collect();
    let has_constraints = !constraint_blocks.is_empty();

    // Per-field validators. Emit a
    // `validate(&self)` method that runs each user-defined validator
    // and aggregates errors into `FormErrors`.
    let validator_calls: Vec<_> = fields_info
        .iter()
        .filter_map(|fi| {
            let ident = &fi.ident;
            let name_lit = &fi.de_name;
            let method_ident = fi.attrs.validate.as_ref()?;
            Some(quote! {
                if __sent(#name_lit) {
                    if let ::core::result::Result::Err(__e) = Self::#method_ident(&self.#ident) {
                        __errors.add(#name_lit.to_owned(), __e);
                    }
                }
            })
        })
        .collect();
    // Cross-field `validate(&self)`. If the
    // container declared `#[serializer(validate = "fn_name")]`,
    // the macro-generated `validate(&self)` runs every per-field
    // validator first, then calls the user's cross-field method,
    // merging its `FormErrors` into the per-field errors. Either
    // alone is enough to emit the wrapper.
    let cross_validate_call = container.cross_validate.as_ref().map(|method_ident| {
        quote! {
            // Merge cross-field errors into the per-field bucket so
            // a single .validate() call surfaces both layers.
            if let ::core::result::Result::Err(__cross) = self.#method_ident() {
                __errors.merge(__cross);
            }
        }
    });
    let has_validators = !validator_calls.is_empty() || container.cross_validate.is_some();
    // Anything to run? Declarative constraints (for any writable field) +
    // per-field validators + cross-field hook.
    let has_run_validations = has_validators || has_constraints;
    // Shared body: declarative field constraints first (length / range /
    // choices, serializer-attr-or-model), then per-field validators, then
    // the cross-field hook. Field rules run only where `__sent(name)`.
    let checks = quote! {
        let mut __errors = #root::__rt::forms::FormErrors::default();
        #( #constraint_blocks )*
        #( #validator_calls )*
        #cross_validate_call
        if __errors.is_empty() {
            ::core::result::Result::Ok(())
        } else {
            ::core::result::Result::Err(__errors)
        }
    };
    let validate_body = quote! {
        <Self as #root::__rt::serializer::ModelSerializer>::validate_sent(self, &|_: &str| true)
    };
    // Inherent `validate(&self)` — kept for back-compat with direct
    // `serializer.validate()` calls that don't import `ModelSerializer`.
    // Emitted only when the serializer declares per-field/cross-field
    // validators (unchanged rule) so it never collides with a
    // hand-written inherent `validate`.
    let validate_method = if has_validators {
        quote! {
            impl #struct_name {
                /// Run the declarative field constraints, every
                /// `#[serializer(validate = "...")]` per-field validator,
                /// and (when declared) the container-level cross-field
                /// validator. Aggregates errors into `FormErrors` keyed by
                /// the field name. Returns `Ok(())` when all pass.
                pub fn validate(&self) -> ::core::result::Result<(), #root::__rt::forms::FormErrors> {
                    #validate_body
                }
            }
        }
    } else {
        quote! {}
    };
    // Trait-method override so the type-erased ViewSet write path can
    // dispatch `ModelSerializer::validate` generically. Emitted whenever
    // there's anything to run (declarative constraints inherited from the
    // model count); otherwise the trait's default no-op is used.
    let trait_validate_override = if has_run_validations {
        quote! {
            fn validate(&self) -> ::core::result::Result<(), #root::__rt::forms::FormErrors> {
                #validate_body
            }

            fn validate_sent(
                &self,
                __sent: &dyn ::core::ops::Fn(&str) -> bool,
            ) -> ::core::result::Result<(), #root::__rt::forms::FormErrors> {
                #checks
            }
        }
    } else {
        quote! {}
    };

    // For every `#[serializer(many = S)]` field, emit a
    // `pub fn set_<field>(&mut self, models: &[<S::Model>]) -> &mut Self`
    // helper that maps the parents through `S::from_model`.
    let many_setters: Vec<_> = fields_info
        .iter()
        .filter_map(|fi| {
            let many_ty = fi.attrs.many.as_ref()?;
            let ident = &fi.ident;
            let setter = syn::Ident::new(&format!("set_{}", ident_name(ident)), ident.span());
            Some(quote! {
                /// Populate this `many` field by mapping each parent model
                /// through the inner serializer's `from_model`. Call after
                /// fetching the M2M / one-to-many children since
                /// `from_model` itself can't await an SQL query.
                pub fn #setter(
                    &mut self,
                    models: &[<#many_ty as #root::__rt::serializer::ModelSerializer>::Model],
                ) -> &mut Self {
                    self.#ident = models.iter()
                        .map(<#many_ty as #root::__rt::serializer::ModelSerializer>::from_model)
                        .collect();
                    self
                }
            })
        })
        .collect();
    let many_setters_impl = if many_setters.is_empty() {
        quote! {}
    } else {
        quote! {
            impl #struct_name {
                #( #many_setters )*
            }
        }
    };

    // Generate custom Serialize: skip write_only and serde-skipped fields
    let output_fields: Vec<_> = fields_info
        .iter()
        .filter(|fi| !fi.attrs.write_only && !fi.serde.skip_ser)
        .collect();
    // `skip_serializing_if` fields count only when rendered.
    let output_field_count = output_fields.iter().map(|fi| {
        let ident = &fi.ident;
        if let Some(pred) = &fi.serde.skip_ser_if {
            quote! { + if #pred(&self.#ident) { 0 } else { 1 } }
        } else {
            quote! { + 1 }
        }
    });
    let output_field_count = quote! { 0usize #( #output_field_count )* };
    let serialize_fields = output_fields.iter().map(|fi| {
        let ident = &fi.ident;
        let name_lit = &fi.ser_name;
        if let Some(pred) = &fi.serde.skip_ser_if {
            quote! {
                if #pred(&self.#ident) {
                    __state.skip_field(#name_lit)?;
                } else {
                    __state.serialize_field(#name_lit, &self.#ident)?;
                }
            }
        } else {
            quote! { __state.serialize_field(#name_lit, &self.#ident)?; }
        }
    });

    // writable_fields: normal + write_only.
    // Exclude:
    //   - `read_only` — server-computed.
    //   - `skip` — caller sets manually post-from_model.
    //   - `method` — computed from a Self::fn(&model) call; accepting
    //     it on write is meaningless.
    //   - `nested` / `many` — populated from related-model data, not
    //     from a field on the wire body.
    // Without this filter, `method` / `nested` / `many` in
    // `writable_fields()` would make the ViewSet write path accept
    // those fields from the JSON body and try to bind them to the SQL
    // UPDATE — a silent no-op at best, a type mismatch at worst.
    // (`is_writable` is defined above, near the constraint codegen.)
    let writable_lits: Vec<_> = fields_info
        .iter()
        .filter(is_writable)
        .map(|fi| fi.de_name.clone())
        .collect();

    // `writable_source_fields`: the MODEL field names of writable
    // serializer fields (source-resolved). The ViewSet write path skips
    // every model column NOT in this set, so `read_only` / `method` /
    // computed fields a client posts are ignored instead of written.
    let writable_source_lits: Vec<String> = fields_info
        .iter()
        .filter(is_writable)
        .map(|fi| {
            fi.attrs
                .source
                .clone()
                .unwrap_or_else(|| ident_name(&fi.ident))
        })
        .collect();

    // `readable_source_fields`: model columns the JSON output copies
    // straight from the model, so `?ordering=` cannot sort on a column
    // the API never shows.
    let readable: Vec<&FieldInfo> = fields_info
        .iter()
        .filter(|fi| {
            !fi.attrs.write_only
                && !fi.serde.skip_ser
                && !fi.attrs.skip
                && !fi.attrs.links
                && !fi.attrs.computed()
                && !fi.attrs.nested
                && fi.attrs.many.is_none()
                && fi.attrs.slug.is_none()
        })
        .collect();
    let readable_source_lits: Vec<String> = readable
        .iter()
        .map(|fi| {
            fi.attrs
                .source
                .clone()
                .unwrap_or_else(|| ident_name(&fi.ident))
        })
        .collect();
    // Their JSON keys, so the ViewSet finds a renamed cursor column.
    let readable_lits: Vec<String> = readable.iter().map(|fi| fi.ser_name.clone()).collect();

    // `from_writable_json`: build a partial instance for input
    // validation. Writable fields are parsed from the JSON body (keyed
    // by serializer field name); every other field defaults. Per-field
    // type errors collect into `FormErrors` keyed by the field name.
    // Construction is field-by-field (not `Self::default()`) so it works
    // for serializers regardless of a struct-level `Default`.
    let from_writable_json_inits: Vec<_> = fields_info
        .iter()
        .map(|fi| {
            let ident = &fi.ident;
            let fname = &fi.de_name;
            let ty = &fi.ty;
            if is_writable(&fi) {
                quote! {
                    #ident: match __obj.and_then(|__o| __o.get(#fname)) {
                        ::core::option::Option::Some(__v) => {
                            match #root::__rt::serde_json::from_value::<#ty>(
                                ::core::clone::Clone::clone(__v),
                            ) {
                                ::core::result::Result::Ok(__x) => __x,
                                ::core::result::Result::Err(__e) => {
                                    __errors.add(#fname.to_owned(), __e.to_string());
                                    ::core::default::Default::default()
                                }
                            }
                        }
                        ::core::option::Option::None => ::core::default::Default::default(),
                    }
                }
            } else {
                quote! { #ident: ::core::default::Default::default() }
            }
        })
        .collect();
    // `validate_patch`: overlay each sent writable field on the stored row.
    let patch_overlays: Vec<_> = fields_info
        .iter()
        .filter(is_writable)
        .map(|fi| {
            let ident = &fi.ident;
            let fname = &fi.de_name;
            let ty = &fi.ty;
            quote! {
                if let ::core::option::Option::Some(__v) = __obj.and_then(|__o| __o.get(#fname)) {
                    match #root::__rt::serde_json::from_value::<#ty>(::core::clone::Clone::clone(__v)) {
                        ::core::result::Result::Ok(__x) => __merged.#ident = __x,
                        ::core::result::Result::Err(__e) => {
                            __errors.add(#fname.to_owned(), __e.to_string());
                        }
                    }
                }
            }
        })
        .collect();
    // OpenAPI: emit `impl OpenApiSchema` when our `openapi` feature is on.
    // Only includes fields shown in JSON output (skips write_only). For each
    // `Option<T>` field, omit from `required` and add `.nullable()`.
    let openapi_impl = {
        #[cfg(feature = "openapi")]
        {
            let property_calls = output_fields.iter().map(|fi| {
                let name_lit = &fi.ser_name;
                let ty = &fi.ty;
                let nullable_call = if is_option(ty) {
                    quote! { .nullable() }
                } else {
                    quote! {}
                };
                // The bounds `validate()` enforces on a written field.
                let limits_call = is_writable(fi).then(|| {
                    let mname = fi
                        .attrs
                        .source
                        .clone()
                        .unwrap_or_else(|| ident_name(&fi.ident));
                    let (a, b, c, d) = (
                        opt_u64(fi.attrs.max_length),
                        opt_u64(fi.attrs.min_length),
                        opt_i64(fi.attrs.min),
                        opt_i64(fi.attrs.max),
                    );
                    quote! {
                        .field_limits(
                            <#model_path as #root::__rt::core::Model>::SCHEMA.field(#mname),
                            #a, #b, #c, #d,
                        )
                    }
                });
                quote! {
                    .property(
                        #name_lit,
                        (&#root::__rt::openapi::SchemaOf::<#ty>::NEW).field_schema()
                            #limits_call
                            #nullable_call,
                    )
                }
            });
            // A `requires_perm` field is absent for some callers.
            let required_lits: Vec<_> = output_fields
                .iter()
                .filter(|fi| {
                    !is_option(&fi.ty)
                        && fi.serde.skip_ser_if.is_none()
                        && fi.attrs.requires_perm.is_none()
                })
                .map(|fi| fi.ser_name.clone())
                .collect();
            quote! {
                impl #root::__rt::openapi::OpenApiSchema for #struct_name {
                    fn openapi_schema() -> #root::__rt::openapi::Schema {
                        #[allow(unused_imports)]
                        use #root::__rt::openapi::{FromSchema as _, FromTextEnum as _};
                        #root::__rt::openapi::Schema::object()
                            #( #property_calls )*
                            .required::<_, &str>([ #( #required_lits ),* ])
                    }
                }
            }
        }
        #[cfg(not(feature = "openapi"))]
        {
            quote! {}
        }
    };

    // The other tables a `nested`, `many` or `slug` field renders rows of.
    let related_tables = fields_info.iter().filter_map(|fi| {
        let name = &fi.ser_name;
        if let Some(inner) = &fi.attrs.many {
            return Some(quote! {
                (#name, <<#inner as #root::__rt::serializer::ModelSerializer>::Model
                    as #root::__rt::core::Model>::SCHEMA.table)
            });
        }
        if !(fi.attrs.nested || fi.attrs.slug.is_some()) {
            return None;
        }
        let src_name = fi
            .attrs
            .source
            .as_deref()
            .unwrap_or(&ident_name(&fi.ident))
            .to_owned();
        let src_ident = ident_from_name(&src_name, fi.ident.span());
        Some(quote! {
            (#name, #root::__rt::serializer::relation_table(|__m: &#model_path| &__m.#src_ident))
        })
    });

    // `from_model_in`: a field the caller lacks the codename for is defaulted.
    let hide_resets = fields_info.iter().filter_map(|fi| {
        let perm = fi.attrs.requires_perm.as_ref()?;
        let ident = &fi.ident;
        Some(quote! {
            if !__ctx.has_perm(#perm) {
                __s.#ident = ::core::default::Default::default();
            }
        })
    });
    // `to_value_in`: the output fields this caller may see; nested ones
    // render for the caller too.
    let value_in_fields = output_fields.iter().map(|fi| {
        let ident = &fi.ident;
        let name_lit = &fi.ser_name;
        let value = if fi.attrs.nested || fi.attrs.many.is_some() {
            quote!(#root::__rt::serializer::RenderIn::render_in(&self.#ident, __ctx))
        } else {
            quote! {
                #root::__rt::serde_json::to_value(&self.#ident)
                    .unwrap_or(#root::__rt::serde_json::Value::Null)
            }
        };
        let mut insert = quote! { __m.insert(::std::string::String::from(#name_lit), #value); };
        if let Some(pred) = &fi.serde.skip_ser_if {
            insert = quote! { if !#pred(&self.#ident) { #insert } };
        }
        if let Some(perm) = &fi.attrs.requires_perm {
            insert = quote! { if __ctx.has_perm(#perm) { #insert } };
        }
        insert
    });
    let own_context = fields_info.iter().any(|fi| {
        fi.attrs.requires_perm.is_some() || fi.attrs.context || fi.attrs.computed_batch.is_some()
    });
    // `computed_batch`: each function once per batch, skipped for a caller
    // who may not see its field.
    let batch_fills: Vec<_> = fields_info
        .iter()
        .filter_map(|fi| {
            let func = fi.attrs.computed_batch.as_ref()?;
            let ident = &fi.ident;
            let shown = match &fi.attrs.requires_perm {
                Some(p) => quote!(__ctx.has_perm(#p)),
                None => quote!(true),
            };
            Some(quote! {
                if #shown {
                    let mut __by_key = #root::__rt::serializer::computed_by_key(
                        Self::#func(__ctx, __pool, __models).await?,
                    );
                    for (__s, __m) in __out.iter_mut().zip(__models) {
                        if let ::core::option::Option::Some(__v) =
                            __by_key.remove(&__m.__rustango_pk_value().to_display_string())
                        {
                            __s.#ident = __v;
                        }
                    }
                }
            })
        })
        .collect();
    let computed_batch = if batch_fills.is_empty() {
        quote! {}
    } else {
        quote! {
            fn has_computed_batch() -> bool { true }

            fn computed_batch<'__a>(
                __models: &'__a [Self::Model],
                __out: &'__a mut [Self],
                __ctx: &'__a #root::__rt::serializer::SerializerContext,
                __pool: &'__a #root::__rt::sql::Pool,
            ) -> ::core::option::Option<#root::__rt::serializer::ComputedBatch<'__a>> {
                ::core::option::Option::Some(::std::boxed::Box::pin(async move {
                    #( #batch_fills )*
                    ::core::result::Result::Ok(())
                }))
            }
        }
    };
    let child_context = fields_info
        .iter()
        .filter(|fi| fi.attrs.nested || fi.attrs.many.is_some())
        .map(|fi| {
            let ty = &fi.ty;
            quote!(|| <#ty as #root::__rt::serializer::RenderIn>::uses_context())
        });
    // `prefetch_many`: one arm per `many` field, keyed by its relation
    // (`source`, else the field name).
    let prefetch_arms: Vec<_> = fields_info
        .iter()
        .filter_map(|fi| {
            let inner = fi.attrs.many.as_ref()?;
            let ident = &fi.ident;
            let relation = fi
                .attrs
                .source
                .clone()
                .unwrap_or_else(|| ident_name(&fi.ident));
            Some(quote! {
                #relation => ::core::option::Option::Some(batch.run::<#inner>(#relation, |__s, __kids, __ctx| {
                    __s.#ident = __kids
                        .iter()
                        .map(|__k| <#inner as #root::__rt::serializer::ModelSerializer>::from_model_in(__k, __ctx))
                        .collect();
                })),
            })
        })
        .collect();
    let prefetch_many = if prefetch_arms.is_empty() {
        quote! {}
    } else {
        quote! {
            fn prefetch_many<'__a>(
                relation: &str,
                batch: #root::__rt::serializer::PrefetchBatch<'__a, Self>,
            ) -> ::core::option::Option<#root::__rt::serializer::PrefetchRun<'__a>>
            where
                Self: '__a,
            {
                match relation {
                    #( #prefetch_arms )*
                    _ => ::core::option::Option::None,
                }
            }
        }
    };
    let from_model_plain = from_model_fields(false, true).collect::<Vec<_>>();
    let any_strict = fields_info.iter().any(|fi| fi.attrs.nested_strict);
    // PATCH overlays the body on the stored row, whose FKs are not loaded.
    let patch_base = if any_strict {
        let lenient = from_model_fields(false, false);
        quote!({
            let model = __stored;
            Self { #( #lenient ),* }
        })
    } else {
        quote!(<Self as #root::__rt::serializer::ModelSerializer>::from_model(__stored))
    };
    // A ViewSet renders an unloaded `nested(strict)` field as `null`.
    let null_nested: Vec<_> = fields_info
        .iter()
        .filter(|fi| fi.attrs.nested)
        .map(|fi| {
            let ty = &fi.ty;
            let key = &fi.ser_name;
            let strict = fi.attrs.nested_strict;
            let src_name = fi
                .attrs
                .source
                .clone()
                .unwrap_or_else(|| ident_name(&fi.ident));
            let src_ident = ident_from_name(&src_name, fi.ident.span());
            quote! {
                #root::__rt::serializer::null_unloaded_nested::<
                    _,
                    <#ty as #root::__rt::serializer::RenderIn>::Ser,
                >(&model.#src_ident, #strict, __out, #key);
            }
        })
        .collect();
    let null_unloaded = if null_nested.is_empty() {
        quote! {}
    } else {
        quote! {
            fn null_unloaded(
                model: &Self::Model,
                __out: &mut #root::__rt::serde_json::Value,
            ) {
                #( #null_nested )*
            }
        }
    };
    let has_strict_nested = if any_strict {
        quote! { fn has_strict_nested() -> bool { true } }
    } else {
        quote! {}
    };
    // Writable fields a caller without the codename may not send.
    let write_perm_lits: Vec<_> = fields_info
        .iter()
        .filter(|fi| is_writable(fi) || fi.attrs.links)
        .filter_map(|fi| {
            let perm = fi.attrs.requires_perm.as_ref()?;
            let key = &fi.de_name;
            Some(quote!((#key, #perm)))
        })
        .collect();
    let write_perms = if write_perm_lits.is_empty() {
        quote! {}
    } else {
        quote! {
            fn write_perms() -> &'static [(&'static str, &'static str)] {
                &[ #( #write_perm_lits ),* ]
            }
        }
    };
    let validate_in = container.validate_in.as_ref().map(|method| {
        quote! {
            const CHECKS_IN_TX: bool = true;

            fn check_in_tx<'__a>(
                &'__a self,
                __ctx: &'__a mut #root::__rt::serializer::ValidateCtx<'_>,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<(), #root::__rt::serializer::HookError>,
                > + ::core::marker::Send + '__a,
            >> {
                ::std::boxed::Box::pin(async move {
                    self.#method(__ctx).await.map_err(::core::convert::Into::into)
                })
            }
        }
    });
    let is_shown = |fi: &&FieldInfo| !fi.attrs.write_only && !fi.serde.skip_ser;
    let source_of = |fi: &FieldInfo| {
        fi.attrs
            .source
            .clone()
            .unwrap_or_else(|| ident_name(&fi.ident))
    };
    // `many(writable)`: what the ViewSet stores and shows.
    let links: Vec<&FieldInfo> = fields_info.iter().filter(|fi| fi.attrs.links).collect();
    let link_methods = if links.is_empty() {
        quote! {}
    } else {
        let fields = links.iter().map(|fi| {
            let (key, relation, ty, shown) = (&fi.de_name, source_of(fi), &fi.ty, is_shown(fi));
            let perm = match &fi.attrs.requires_perm {
                Some(p) => quote!(::core::option::Option::Some(#p)),
                None => quote!(::core::option::Option::None),
            };
            quote! {
                #root::__rt::sql::m2m::LinkField {
                    key: #key,
                    relation: #relation,
                    ty: <#ty as #root::__rt::sql::m2m::LinkKeys>::TYPE,
                    shown: #shown,
                    perm: #perm,
                }
            }
        });
        let fills = links.iter().map(|fi| {
            let (key, ident) = (&fi.de_name, &fi.ident);
            quote! {
                #key => {
                    self.#ident = #root::__rt::serde_json::from_value(
                        #root::__rt::serde_json::Value::Array(__keys),
                    )?;
                }
            }
        });
        quote! {
            fn link_fields() -> &'static [#root::__rt::sql::m2m::LinkField] {
                &[ #( #fields ),* ]
            }

            fn link_owner(model: &Self::Model) -> #root::__rt::core::SqlValue {
                model.__rustango_pk_value()
            }

            fn fill_link(
                &mut self,
                __key: &str,
                __keys: ::std::vec::Vec<#root::__rt::serde_json::Value>,
            ) -> ::core::result::Result<(), #root::__rt::serde_json::Error> {
                match __key {
                    #( #fills )*
                    _ => {}
                }
                ::core::result::Result::Ok(())
            }
        }
    };
    // App code may read any loaded FK, so then no join is known unused.
    let joined_fields = if fields_info.iter().any(|fi| fi.attrs.computed()) {
        quote! {}
    } else {
        let sources = fields_info
            .iter()
            .filter(|fi| fi.attrs.nested || fi.attrs.slug.is_some())
            .map(source_of);
        quote! {
            fn joined_fields() -> ::core::option::Option<&'static [&'static str]> {
                ::core::option::Option::Some(&[ #( #sources ),* ])
            }
        }
    };
    // A computed field has no column: `fn` cannot be a field's name.
    let field_guards = fields_info
        .iter()
        .filter(|fi| !fi.attrs.skip)
        .filter_map(|fi| {
            let (shown, written) = (is_shown(&fi), is_writable(&fi) || fi.attrs.links);
            if !shown && !written {
                return None;
            }
            let column = if fi.attrs.computed() {
                format!("fn {}", ident_name(&fi.ident))
            } else {
                source_of(fi)
            };
            let perm = match &fi.attrs.requires_perm {
                Some(p) => quote!(::core::option::Option::Some(#p)),
                None => quote!(::core::option::Option::None),
            };
            let child = (shown && (fi.attrs.nested || fi.attrs.many.is_some())).then(|| {
                let ty = &fi.ty;
                quote!(__out.child::<<#ty as #root::__rt::serializer::RenderIn>::Ser>();)
            });
            Some(quote! {
                __out.field(#column, #perm, (#shown, #written));
                #child
            })
        });
    let field_guards = quote! {
        fn field_guards(__out: &mut #root::__rt::serializer::FieldGuards) {
            #( #field_guards )*
        }
    };
    #[cfg(feature = "openapi")]
    let shape = quote! {
        fn shape() -> ::core::option::Option<#root::__rt::openapi::Schema> {
            ::core::option::Option::Some(
                <Self as #root::__rt::openapi::OpenApiSchema>::openapi_schema(),
            )
        }
    };
    #[cfg(not(feature = "openapi"))]
    let shape = quote! {};
    // The trait defaults fit a serializer that neither reads the caller
    // nor holds a serializer that might.
    let has_children = fields_info
        .iter()
        .any(|fi| fi.attrs.nested || fi.attrs.many.is_some());
    let context_methods = if own_context || has_children {
        let from_model_ctx = from_model_fields(true, false).collect::<Vec<_>>();
        quote! {
            fn from_model_in(
                model: &Self::Model,
                __ctx: &#root::__rt::serializer::SerializerContext,
            ) -> Self {
                #[allow(unused_mut)]
                let mut __s = Self {
                    #( #from_model_ctx ),*
                };
                #( #hide_resets )*
                __s
            }

            fn to_value_in(
                &self,
                __ctx: &#root::__rt::serializer::SerializerContext,
            ) -> #root::__rt::serde_json::Value {
                #[allow(unused_mut)]
                let mut __m = #root::__rt::serde_json::Map::new();
                #( #value_in_fields )*
                #root::__rt::serde_json::Value::Object(__m)
            }

            fn uses_context() -> bool {
                #own_context #( #child_context )*
            }

            #null_unloaded
        }
    } else {
        quote! {}
    };

    Ok(quote! {
        impl #root::__rt::serializer::ModelSerializer for #struct_name {
            type Model = #model_path;

            #context_methods

            #prefetch_many

            #computed_batch

            #link_methods

            #has_strict_nested

            #write_perms

            #joined_fields

            #field_guards

            #shape

            fn related_tables() -> ::std::vec::Vec<(&'static str, &'static str)> {
                ::std::vec![ #( #related_tables ),* ]
            }

            fn from_model(model: &Self::Model) -> Self {
                Self {
                    #( #from_model_plain ),*
                }
            }

            fn writable_fields() -> &'static [&'static str] {
                &[ #( #writable_lits ),* ]
            }

            fn writable_source_fields() -> &'static [&'static str] {
                &[ #( #writable_source_lits ),* ]
            }

            fn readable_source_fields() -> &'static [&'static str] {
                &[ #( #readable_source_lits ),* ]
            }

            fn readable_fields() -> &'static [&'static str] {
                &[ #( #readable_lits ),* ]
            }

            fn from_writable_json(
                __body: &#root::__rt::serde_json::Value,
            ) -> ::core::result::Result<Self, #root::__rt::forms::FormErrors> {
                let mut __errors = #root::__rt::forms::FormErrors::default();
                let __obj = __body.as_object();
                let __out = Self {
                    #( #from_writable_json_inits ),*
                };
                if __errors.is_empty() {
                    ::core::result::Result::Ok(__out)
                } else {
                    ::core::result::Result::Err(__errors)
                }
            }

            fn validate_patch(
                __stored: &Self::Model,
                __body: &#root::__rt::serde_json::Value,
            ) -> ::core::result::Result<(), #root::__rt::forms::FormErrors> {
                let __obj = __body.as_object();
                let __merged =
                    <Self as #root::__rt::serializer::ModelSerializer>::merged_with(__stored, __body)?;
                // Only the keys the body carries.
                <Self as #root::__rt::serializer::ModelSerializer>::validate_sent(
                    &__merged,
                    &|__n: &str| __obj.is_some_and(|__o| __o.contains_key(__n)),
                )
            }

            fn merged_with(
                __stored: &Self::Model,
                __body: &#root::__rt::serde_json::Value,
            ) -> ::core::result::Result<Self, #root::__rt::forms::FormErrors> {
                #[allow(unused_mut)]
                let mut __errors = #root::__rt::forms::FormErrors::default();
                let __obj = __body.as_object();
                #[allow(unused_mut)]
                let mut __merged = #patch_base;
                #( #patch_overlays )*
                if __errors.is_empty() {
                    ::core::result::Result::Ok(__merged)
                } else {
                    ::core::result::Result::Err(__errors)
                }
            }

            #validate_in

            #trait_validate_override
        }

        impl #root::__rt::serde::Serialize for #struct_name {
            fn serialize<S>(&self, serializer: S)
                -> ::core::result::Result<S::Ok, S::Error>
            where
                S: #root::__rt::serde::Serializer,
            {
                use #root::__rt::serde::ser::SerializeStruct;
                let mut __state = serializer.serialize_struct(
                    #struct_name_lit,
                    #output_field_count,
                )?;
                #( #serialize_fields )*
                __state.end()
            }
        }

        #openapi_impl

        #validate_method

        #many_setters_impl
    })
}

/// Returns true if `ty` looks like `Option<T>` (any path ending in `Option`).
/// Only used by the `openapi`-gated emission of `OpenApiSchema`; muted
/// when the feature is off.
#[cfg_attr(not(feature = "openapi"), allow(dead_code))]
fn is_option(ty: &syn::Type) -> bool {
    if let syn::Type::Path(p) = ty {
        if let Some(last) = p.path.segments.last() {
            return last.ident == "Option";
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use proc_macro2::TokenStream;
    use quote::quote;

    /// `syn::Ident::new` panicked on these.
    #[test]
    fn a_name_that_is_no_ident_is_refused() {
        let refusal = |container: TokenStream, field: TokenStream| {
            let input = syn::parse2(quote! {
                #[serializer(model = Post, #container)]
                struct S {
                    #[serializer(#field)]
                    title: String,
                }
            });
            match super::expand_serializer(&input.expect("a struct")) {
                Ok(_) => "accepted".to_owned(),
                Err(e) => e.to_string(),
            }
        };
        for container in [quote!(validate = "Self::ok"), quote!(validate_in = "")] {
            let said = refusal(container, quote!(read_only));
            assert!(said.contains("not a valid Rust name"), "{said}");
        }
        for field in [
            quote!(method = "a-b"),
            quote!(validate = "a b"),
            quote!(slug = "owner.name"),
            quote!(source = "owner.name"),
            quote!(computed_batch = "1st"),
        ] {
            let said = refusal(quote!(), field.clone());
            assert!(said.contains("not a valid Rust name"), "{field}: {said}");
        }
        assert_eq!(refusal(quote!(), quote!(source = "type")), "accepted");
    }
}
