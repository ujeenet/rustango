//! Proc-macros for rustango.
//!
//! v0.1 ships `#[derive(Model)]`, which emits:
//! * a `Model` impl carrying a static `ModelSchema`,
//! * an `inventory::submit!` so the model is discoverable from the registry,
//! * an inherent `objects()` returning a `QuerySet<Self>`,
//! * a `sqlx::FromRow` impl so query results decode into the struct.

// Token choices read as `match opt { Some(..) => quote!(..), None => quote!(..) }`.
#![allow(clippy::single_match_else, clippy::map_unwrap_or)]

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{parse_macro_input, DeriveInput};

/// Resolve the consumer's local name for the `rustango` crate so the
/// macro-emitted code keeps compiling when a downstream `Cargo.toml`
/// renames the dep (`[dependencies] orm = { package = "rustango", … }`)
/// or when the standalone `rustango-orm` crate ships in a future
/// slice of the [orm-extract epic](https://github.com/ujeenet/rustango/issues/149).
///
/// Returns one of:
/// - `quote!(::rustango)` — the consumer IS the `rustango` crate
///   itself. We emit the absolute path `::rustango` (NOT `crate`)
///   because examples and integration tests inside the rustango
///   package compile as separate binaries — their own `crate::`
///   namespace is the example/test file, not rustango's lib root.
///   The absolute `::rustango` resolves correctly in both contexts
///   (rustango lib code AND rustango/examples/*.rs).
/// - `quote!(::ident)` — the consumer renamed the dep; emit the
///   user's chosen ident.
/// - `quote!(::rustango)` — fallback when `proc-macro-crate` can't
///   read the manifest (rare; preserves today's behavior).
///
/// Issue [#142](https://github.com/ujeenet/rustango/issues/142).
///
/// Emitted paths go through `#root::__rt::…` only (guarded by a test).
pub(crate) fn rustango_root() -> TokenStream2 {
    use proc_macro_crate::{crate_name, FoundCrate};
    match crate_name("rustango") {
        Ok(FoundCrate::Name(name)) => {
            let ident = proc_macro2::Ident::new(&name, proc_macro2::Span::call_site());
            quote!(::#ident)
        }
        Ok(FoundCrate::Itself) | Err(_) => quote!(::rustango),
    }
}

mod col;
mod data_step;
mod embed;
mod form;
mod main_attr;
mod model;
mod q;
mod serializer;
#[cfg(test)]
mod snapshot_tests;
mod text_enum;
mod util;
mod viewset;

use embed::{expand_embed_migrations, expand_embed_static};
use form::expand_form;
use main_attr::expand_main;
use model::expand;
use q::expand_q;
use serializer::expand_serializer;
use viewset::expand_viewset;

/// Derive `rustango::core::TextEnum` on a fieldless enum: stored as text,
/// with `Display`, `FromStr` and serde as the stored value.
#[proc_macro_derive(TextEnum, attributes(text_enum))]
pub fn derive_text_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    text_enum::expand(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive a `Model` impl. See crate docs for the supported attributes.
#[proc_macro_derive(Model, attributes(rustango, rgo))]
pub fn derive_model(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive a `router(prefix, pool) -> axum::Router` associated method on a
/// marker struct, wiring the full CRUD `ViewSet` in one annotation.
///
/// ```ignore
/// #[derive(ViewSet)]
/// #[viewset(
///     model        = Post,
///     fields       = "id, title, body, author_id",
///     filter_fields = "author_id",
///     search_fields = "title, body",
///     ordering     = "-published_at",
///     page_size    = 20,
///     allow_anonymous, // or `read_only` / `permissions(...)`
/// )]
/// pub struct PostViewSet;
///
/// // Mount into your app:
/// let app = Router::new()
///     .merge(PostViewSet::router("/api/posts", pool.clone()));
/// ```
///
/// Attributes:
/// * `model = TypeName` — *required*. The `#[derive(Model)]` struct whose
///   `SCHEMA` constant drives the endpoints.
/// * `fields = "a, b, c"` — *required*. The only scalar fields list/retrieve
///   JSON renders and create/update accept; other body keys are ignored.
/// * `filter_fields = "a, b"` — fields filterable via `?a=v` query params.
/// * `search_fields = "a, b"` — fields searched by `?search=...`.
/// * `ordering = "a, -b"` — default list ordering; prefix `-` for DESC.
/// * `page_size = N` — default page size (default: 20; requests are capped
///   at `ViewSet::max_page_size`, default 100).
/// * `read_only` — flag; wires only `list` + `retrieve` (no mutations).
/// * `allow_anonymous` — flag; write actions without codenames are
///   intended. Without it (or `read_only`) they refuse to mount.
/// * `serializer = SomeSerializer` — render list / retrieve / create
///   responses through a `#[derive(Serializer)]` type instead of the
///   default field-level projection (`read_only` / `source` / `method`
///   / `write_only` overrides apply). Tri-dialect. Requires the
///   `serializer` feature.
/// * `permissions(list = "...", retrieve = "...", create = "...",
///   update = "...", destroy = "...")` — codenames required per action.
/// * `filter_backend = expr` — a `ViewSetFilter` (a unit struct, a call
///   or a closure), as `ViewSet::filter_backend`; repeat it to stack.
#[proc_macro_derive(ViewSet, attributes(viewset))]
pub fn derive_viewset(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_viewset(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive `rustango::forms::Form` (slice 8.4B). Generates a
/// `parse(&HashMap<String, String>) -> Result<Self, FormErrors>` impl
/// that walks every named field and:
///
/// * Parses the string value into the field's Rust type (`String`,
///   `i32`, `i64`, `f32`, `f64`, `bool`, plus `Option<T>` for the
///   nullable case).
/// * Applies any `#[form(min = ..)]` / `#[form(max = ..)]` /
///   `#[form(min_length = ..)]` / `#[form(max_length = ..)]`
///   validators in declaration order, returning `FormError::Parse`
///   on the first failure.
///
/// Example:
///
/// ```ignore
/// #[derive(Form)]
/// pub struct CreateItemForm {
///     #[form(min_length = 1, max_length = 64)]
///     pub name: String,
///     #[form(min = 0, max = 150)]
///     pub age: i32,
///     pub active: bool,
///     pub email: Option<String>,
/// }
///
/// let parsed = CreateItemForm::parse(&form_map)?;
/// ```
#[proc_macro_derive(Form, attributes(form))]
pub fn derive_form(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_form(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive `rustango::api::serializer::ModelSerializer` for a struct.
/// (intra-doc link disabled — the macro crate doesn't depend on
/// `rustango` itself, so rustdoc can't resolve the path.)
///
/// # Container attribute (required)
/// `#[serializer(model = TypeName)]` — the [`Model`] type this serializer maps from.
///
/// # Field attributes
/// - `#[serializer(read_only)]` — mapped from model; included in JSON output; excluded from `writable_fields()`
/// - `#[serializer(write_only)]` — `Default::default()` in `from_model`; excluded from JSON output; included in `writable_fields()`
/// - `#[serializer(source = "field_name")]` — reads from `model.field_name` instead of `model.<field_ident>`
/// - `#[serializer(skip)]` — `Default::default()` in `from_model`; included in JSON output; excluded from `writable_fields()` (user sets manually)
/// - `#[serializer(method = "fn_name")]` — computed field: calls `Self::fn_name(&model)` for the field value; excluded from `writable_fields()`
/// - `#[serializer(nested)]` / `nested(strict)` — auto-resolves nested serializer from a loaded `ForeignKey`; excluded from `writable_fields()`
/// - `#[serializer(many = ChildSerializer)]` — collection of nested serializers; populated via macro-emitted `set_<field>(&[Child::Model])`; excluded from `writable_fields()`
/// - `#[serializer(slug = "name")]` — render a relation (`ForeignKey<T>` or `Option<ForeignKey<T>>`) as one of its fields: clones the loaded parent's `name`; excluded from `writable_fields()` (v0.44)
/// - `#[serializer(validate = "fn_name")]` — per-field validator surfaced by `Self::validate(&self)`
/// - `#[serializer(max_length = N)]` / `min_length` / `min` / `max` — declarative bounds checked on
///   write; auto-inherit from the model's `FieldSchema` (`max_length`/`min`/`max`/`choices`) when
///   no attr is given, override it when given (`min_length` is serializer-only)
///
/// The macro also emits a custom `impl serde::Serialize` — do **not** also `#[derive(Serialize)]`.
/// It honours `#[serde(rename, rename_all, skip, skip_serializing, skip_serializing_if,
/// skip_deserializing)]`; other `serde` keys are ignored.
#[proc_macro_derive(Serializer, attributes(serializer, serde))]
pub fn derive_serializer(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_serializer(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Bake every `*.json` migration file in a directory into the binary
/// at compile time. Returns a `&'static [(&'static str, &'static str)]`
/// of `(name, json_content)` pairs, lex-sorted by file stem.
///
/// Engine v2 projects apply them with `rustango::migrate::migrate_embedded_v2`,
/// one macro call per app folder; engine v1 folders with
/// `rustango::migrate::migrate_embedded`. Both run with no
/// filesystem access. The path is relative to the invoking crate's
/// `CARGO_MANIFEST_DIR`; the default is `"./migrations"`.
///
/// ```ignore
/// // engine v2: the system chain, then every app folder
/// rustango::migrate::migrate_embedded_v2(&pool, &[
///     rustango::embed_migrations!("migrations"),
///     rustango::embed_migrations!("blog/migrations"),
/// ]).await?;
/// // engine v1
/// rustango::migrate::migrate_embedded(&pool, rustango::embed_migrations!()).await?;
/// ```
///
/// **Compile-time guarantees**: an engine v2 file's `id` must equal its
/// file stem and its `parents` must be in the same folder. An engine v1
/// file's `name` must equal its file stem, every `prev`
/// reference must point to another migration in the same directory,
/// and the JSON must parse. A broken chain — orphan `prev`, missing
/// predecessor, malformed file — fails at macro-expansion time with
/// a clear `compile_error!`. *No other Rust web framework
/// validates migration chains at compile time*: Cot's migrations are
/// imperative Rust code (no static chain), Loco's are SeaORM
/// up/down (same), Rwf's are raw SQL (no chain at all).
///
/// Each migration is included via `include_str!` so cargo's rebuild
/// detection picks up file *content* changes. Cargo does not watch
/// directory listings, so a new migration file is missed until the
/// crate rebuilds. Add a `build.rs` that tracks the directory:
///
/// ```ignore
/// fn main() { println!("cargo:rerun-if-changed=migrations"); }
/// ```
///
/// A missing directory embeds nothing and emits a deprecation warning.
#[proc_macro]
pub fn embed_migrations(input: TokenStream) -> TokenStream {
    expand_embed_migrations(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Compile a static directory into the binary as a
/// `rustango::http::static_files::EmbeddedDir`. The path is relative to the
/// crate's `Cargo.toml`; names starting with `.` are left out.
///
/// ```text
/// static ASSETS: rustango::http::static_files::EmbeddedDir = rustango::embed_static!("static");
/// ```
///
/// Edits to embedded files rebuild the crate; a new file needs a
/// `build.rs` with `println!("cargo:rerun-if-changed=static");`.
#[proc_macro]
pub fn embed_static(input: TokenStream) -> TokenStream {
    expand_embed_static(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// The column type of `Model::field`, for the `On` parameter of a foreign
/// key to a unique column that is not the primary key:
/// `country: ForeignKey<Country, String, rustango::col!(Country::code)>`.
///
/// Name the Rust field, not the SQL column; it must be `primary_key` or
/// `unique`. Any other field, a misspelling or a wrong key type is a compile error.
#[proc_macro]
pub fn col(input: TokenStream) -> TokenStream {
    col::expand_col(input.into()).into()
}

/// `Q!()` — `Model.field__lookup = value` filter syntax, resolved at
/// compile time against typed columns. Issue #269 / T1.7.
///
/// Each invocation lowers to the equivalent typed-column method call:
///
/// ```ignore
/// // These expand identically:
/// Q!(User.email__icontains = "alice")
/// User::email.ilike("%alice%")
/// ```
///
/// Field-name typos fail the build (the macro emits `User::no_such_field`
/// which doesn't exist) — the headline ergonomic win of this slice over
/// filters keyed by a plain string.
///
/// # Supported lookup suffixes
///
/// * bare `=` / `__exact` → `.eq(value)`
/// * `__iexact` → `.ilike(value)` (case-insensitive equality, no wildcards)
/// * `__ne` → `.ne(value)`
/// * `__gt` / `__gte` / `__lt` / `__lte` → corresponding comparison
/// * `__contains` / `__icontains` → `.like("%v%")` / `.ilike("%v%")`
/// * `__startswith` / `__istartswith` → `.like("v%")` / `.ilike("v%")`
/// * `__endswith` / `__iendswith` → `.like("%v")` / `.ilike("%v")`
/// * `__in` → `.is_in(iterable)`
/// * `__not_in` → `.not_in(iterable)`
/// * `__isnull = true` → `.is_null()`; `__isnull = false` → `.is_not_null()`
/// * `__between` accepts a tuple literal `(lo, hi)` → `.between(lo, hi)`
/// * `__regex` / `__iregex` → `.regex(pattern)` / `.iregex(pattern)`
///
/// Unknown suffixes fail the build with a `compile_error!` pointing at
/// the lookup token.
///
/// # Combine
///
/// Each `Q!()` returns a `TypedFilter<Model>` — chain via the existing
/// `.and()` / `.or()` / `.not()` methods:
///
/// ```ignore
/// User::objects()
///     .where_(
///         Q!(User.active = true)
///             .and(Q!(User.email__icontains = "alice"))
///     )
///     .fetch(&pool).await?;
/// ```
///
/// All emitted code routes through existing per-dialect writers — no new
/// SQL emission machinery. Tri-dialect support is inherent.
#[allow(non_snake_case)]
#[proc_macro]
pub fn Q(input: TokenStream) -> TokenStream {
    expand_q(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// `#[rustango::main]` — the runserver entrypoint. Wraps
/// `#[tokio::main]` and a default `tracing_subscriber` initialisation
/// (env-filter, falling back to `info,sqlx=warn`) so user `main`
/// functions are zero-boilerplate. `RUST_LOG` and
/// `RUSTANGO__LOGGING__FORMAT` (e.g. `json`) come from the real
/// environment, else from `./.env` (only those keys are read):
///
/// ```ignore
/// #[rustango::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     rustango::server::Builder::from_env().await?
///         .migrate("migrations").await?
///         .api(my_app::urls::api())
///         .seed_with(my_app::seed::run).await?
///         .serve("0.0.0.0:8080").await
/// }
/// ```
///
/// Optional `flavor = "current_thread"` passes through to
/// `#[tokio::main]`; default is the multi-threaded runtime.
///
/// The body runs on a thread named `main` with an 8 MiB stack, since
/// Windows gives the real main thread 1 MiB; `stack_size = <bytes>`
/// overrides it. A panic there resumes on the real main thread.
///
/// `logging = false` suppresses the default subscriber, for apps
/// that install their own. Needed whenever the body reaches
/// `Cli::with_logging()` or `logging::Setup`: the subscriber this
/// macro installs gets there first, and `tracing` keeps the first
/// one, so the `[logging]` section would otherwise be read and
/// discarded (#1465).
///
/// ```ignore
/// #[rustango::main(logging = false)]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     rustango::manage::Cli::new()
///         .with_settings_from_env()
///         .with_logging()          // now the first installer
///         .run().await
/// }
/// ```
///
/// Pulls `tracing-subscriber` into the rustango crate behind the
/// `runtime` sub-feature (implied by `tenancy`), so apps that opt
/// out get plain `#[tokio::main]` ergonomics without the dependency.
/// Register an engine v2 data step: `#[rustango::data_step(app = "accounts",
/// id = "move_address_v1")] impl MoveAddressV1 { async fn up(ctx, batch) ... }`.
/// It declares `pub struct MoveAddressV1;` for you.
#[proc_macro_attribute]
pub fn data_step(args: TokenStream, item: TokenStream) -> TokenStream {
    data_step::expand(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[proc_macro_attribute]
pub fn main(args: TokenStream, item: TokenStream) -> TokenStream {
    expand_main(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
