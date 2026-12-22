# Serializers

A serializer turns a model instance into a typed, JSON-ready shape — and back
again on the way in. Declare a struct, annotate its fields, and you get
controlled output (rename, hide, compute, nest), field- and object-level
validation, and a clean hook into ViewSets.

One thing to internalise up front: a Rustango serializer **shapes data, it
doesn't persist it**. There's no `serializer.save()` that writes to the
database — the ORM does that. The serializer maps a model to
JSON (`from_model` → `to_value`), declares which fields are writable, and
validates. You compose it with the ORM and ViewSets rather than routing writes
*through* it.

> **New to a term here?** — *serializer*, *model*, *ORM*? The
> [glossary](glossary.md) defines each in plain language.

[![A Rustango serializer: read_only, source rename, a computed method field, a nested FK, and a write_only field — declared on one struct](img/serializers.png)](img/serializers.png)

> **Source:** `rustango::api::serializer` (`ModelSerializer`, `#[derive(Serializer)]`,
> the `#[serializer(...)]` field attributes) — behind the `serializer` feature
> (on by default).
>
> **Runnable versions:** the minimal serializer ships in the tested
> [`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/src/post_serializer.rs)
> example, and the derive's full behavior is covered by the framework's own
> unit tests — `crates/rustango/tests/serializer_derive.rs` and
> `serializer_cross_validate.rs`. If a snippet looks off, diff against them.

---

## Table of contents
- [Quick start](#quick-start) · [The `ModelSerializer` trait](#the-modelserializer-trait)
- [Field attributes](#field-attributes) — the full reference
- [Computed fields](#computed-fields) · [One query per page](#one-query-for-the-whole-page-computed_batch) · [Nested serializers](#nested-serializers) · [Collections](#collections-many) · [Writable links](#change-the-links-too-manywritable) · [Slug fields](#slug-related-fields)
- [Validation](#validation) · [Enum fields](#enum-fields) · [Unique-together](#unique-together-validation)
- [Hyperlinked output](#hyperlinked-output) · [Serializing lists](#serializing-lists)
- [Using a serializer with a ViewSet](#using-a-serializer-with-a-viewset) · [Validating in a custom handler](#validating-in-a-custom-handler)
- [OpenAPI](#openapi-schemas) · [Scaffolding](#scaffolding) · [Renaming keys](#renaming-and-hiding-keys-with-serde) · [Tweaks & limits](#tweaks-and-current-limits)

---

## Quick start

A serializer is a plain struct with `#[derive(Serializer)]` and a
`#[serializer(model = …)]` pointing at the model it maps from. It needs two
companion derives: `serde::Deserialize` (so it can also parse incoming JSON) and
`Default` (so excluded/optional fields can be initialised).

```rust
use rustango::Serializer;
use rustango::api::serializer::ModelSerializer;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    pub title: String,

    #[serializer(source = "body")]      // JSON key `content`, read from model.body
    pub content: String,

    #[serializer(read_only)]            // in output, never accepted on write
    pub published_at: Auto<DateTime<Utc>>,
}
```

Use it:

```rust
let post = Post::objects().find(42, &pool).await?.expect("post 42");

let one  = PostSerializer::from_model(&post).to_value();   // a JSON object
let many = PostSerializer::many_to_value(&posts);          // a JSON array
```

`from_model` clones the model's fields into the struct (honouring the attributes
below); `to_value` serialises it (skipping `write_only` fields). That's the
whole core loop.

---

## The `ModelSerializer` trait

`#[derive(Serializer)]` implements `ModelSerializer` (plus a `serde::Serialize`
that respects `write_only`, and an `OpenApiSchema` impl under the `openapi`
feature). The trait surface:

| Method | Signature | Notes |
|---|---|---|
| `from_model` | `fn(model: &Self::Model) -> Self` | Map a model → serializer. Generated; not overridable. |
| `to_value` | `fn(&self) -> serde_json::Value` | Serialise to JSON (skips `write_only`). Overridable. |
| `many` | `fn(&[Self::Model]) -> Vec<Self>` | Batch `from_model`. Overridable. |
| `many_to_value` | `fn(&[Self::Model]) -> serde_json::Value` | Batch → JSON array. Overridable. |
| `readable_source_fields` | `fn() -> &'static [&'static str]` | The **model columns** the output copies straight from the model (`source`-resolved; not `write_only`, `skip`, computed or relation fields). `?ordering=` on a ViewSet falls back to these. Generated. |
| `writable_fields` | `fn() -> &'static [&'static str]` | Serializer field names accepted on write (excludes `read_only`, `skip`, `method`, `computed_batch`, `nested`, `many`, `slug`). |
| `writable_source_fields` | `fn() -> &'static [&'static str]` | The **model columns** of the writable fields (`source`-resolved). The ViewSet write path persists only these. Generated. |
| `from_writable_json` | `fn(&Value) -> Result<Self, FormErrors>` | Build an instance from a request body using only the writable fields (the rest default); per-field parse errors → `FormErrors`. Generated. |
| `validate_patch` | `fn(&Self::Model, &Value) -> Result<(), FormErrors>` | Validate a partial update: field rules run only on the keys the body sends; the cross-field hook runs on the stored row with those keys laid over it. Generated. |
| `validate` | `fn(&self) -> Result<(), FormErrors>` | Runs the declarative constraints, then per-field, then cross-field validators. No-op when there is nothing to check. Generated when there is. |

"Overridable" applies to a hand-written `impl ModelSerializer`. The derive
writes its own impl block, so on a derived serializer these methods are fixed;
an inherent method with the same name only changes direct calls, not what a
ViewSet runs.

There is deliberately **no** `create` / `update` / `save` on the trait — writes
go through the ORM (`model.save(&pool)`). When a serializer is wired into a
[ViewSet](viewsets.md), the create/update path uses `from_writable_json()` +
`validate()` + `writable_source_fields()` to validate and filter the request
before saving.

---

## Field attributes

Everything is controlled by `#[serializer(...)]` on each field. The full set:

| Attribute | `from_model` does | In JSON output? | Writable? |
|---|---|---|---|
| *(none)* | maps from the model | yes | yes |
| `read_only` | maps from the model | yes | **no** |
| `write_only` | `Default::default()` | **no** | yes |
| `source = "x"` | maps from `model.x` (renames) | yes | yes |
| `skip` | `Default::default()` — set it yourself | yes | no |
| `method = "fn"` | calls `Self::fn(&model)` | yes | no |
| `computed_batch = "fn"` | `Default::default()`; a ViewSet fills it with one call per page | yes | no |
| `nested` | walks an FK → `Child::from_model(parent)` | yes | no |
| `nested(strict)` | same, but `from_model` panics if the FK wasn't loaded (a ViewSet renders `null` instead) | yes | no |
| `requires_perm = "codename"` | output and input only for a caller holding the codename; see [ViewSets](viewsets.md#permissions-and-throttling) | per caller | per caller |
| `method = "fn", context` | the method also takes the caller: `fn(&Model, &SerializerContext)` | yes | no |
| `many = ChildSer` | inits `Vec::new()`; fill via `set_<field>(&[Child])` | yes | no |
| `many(writable)` | `Vec::new()`; a ViewSet reads and stores the linked keys | yes | yes, through a ViewSet |
| `slug = "name"` | clones `model.<source>.value()?.name` | yes | no |
| `validate = "fn"` | per-field validator run by `validate(&self)` | n/a | n/a |
| `validate_in = "fn"` on the struct | async check of the whole body in the write's transaction; see [Validation](#validation) | n/a | n/a |

**Mutually exclusive** (compile errors if combined): `read_only` + `write_only`;
`method` + `source`; `computed_batch` + `method` / `source` / `nested` / `many` /
`slug` / `write_only`; `slug` + any of `method` / `nested` / `many`.

**Declarative validators.** `max_length = N`, `min_length = N`, `min = N`, and
`max = N` add write-time validation to a field without changing its output shape
(and a field with none of them inherits the model's bounds). See
[Validation](#validation).

`write_only` is for inbound-only data (a password, a one-time token): present in
`writable_fields()`, absent from output. `skip` is the opposite escape hatch —
the field isn't read from the model and isn't writable, so you populate it by
hand after `from_model` (e.g. a list of tag ids you fetch separately).

> **`write_only` does not transform the value.** A `write_only` field is
> accepted on write and persisted **verbatim** — the serializer never hashes or
> encrypts it. For a password, hash it yourself (see [Passwords](auth-passwords.md))
> before `save()`; `read_only` fields, conversely, are silently ignored on write
> rather than rejected.

---

## Computed fields

`method = "fn"` fills a field from a function instead of a column. Declare the
field, then write an associated function `fn(&Model) -> FieldType`; it's called
during `from_model`:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub title: String,
    #[serializer(method = "excerpt")]
    pub excerpt: String,
}

impl PostSerializer {
    fn excerpt(model: &Post) -> String {
        model.body.chars().take(80).collect::<String>() + "…"
    }
}
```

Computed fields are output-only (excluded from `writable_fields()`).

### One query for the whole page: `computed_batch`

A `method` sees one row and cannot ask the database. If you count the comments
of each post, one query per post is slow: 50 posts, 50 queries.
`computed_batch` gets **all** rows of the page at once, so it needs one query.
Think of one trip to the shop with a list, not one trip per item.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(computed_batch = "comment_counts")]
    pub comments: i64,
}

impl PostSerializer {
    async fn comment_counts(
        _ctx: &SerializerContext,
        pool: &Pool,
        posts: &[Post],
    ) -> Result<HashMap<i64, i64>, ExecError> {
        let ids: Vec<i64> = posts.iter().filter_map(|p| p.id.get().copied()).collect();
        let mut counts = HashMap::new();
        for c in Comment::objects().where_(Comment::post_id.is_in(ids)).fetch(pool).await? {
            *counts.entry(c.post_id).or_insert(0) += 1;
        }
        Ok(counts)
    }
}
```

The function returns a map from the **primary key** of a row to its value.

- A row that is not in the map keeps the default of its type (`0`, `""`, `None`).
- It runs once for a list page, a single row and a bulk create alike. An empty
  page does not run it.
- With `tenant_router`, `pool` is the pool of the tenant that asks.
- `requires_perm` works here too. If the caller may not see the field, the
  function does not run.
- If it fails on a read, the answer is a `500`. If it fails after a write, the
  row is already saved, so the answer is a `2xx` with only the key
  (`{"id": 7}`) and the error goes to the log. A client then does not send the
  same row twice.
- Only a ViewSet runs it, and only for its own serializer. Inside a `nested`
  or `many` serializer, and in a plain `from_model`, the field keeps its
  default, so leave it out of a serializer you use there.

---

## Enum fields

An enum is a fixed list of choices, like the sizes S, M and L. A model field stored
as a [`TextEnum`](models.md#enum-fields-stored-as-text) goes into a serializer as it is:

```rust
#[derive(rustango::TextEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
pub enum Status { #[default] Draft, OnAir }

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostOut {
    pub title: String,
    pub status: Status, // "draft" / "on_air"
}
```

```text
POST /api/posts {"title": "Hi", "status": "burnt"}
422 { "error": "validation_failed", "details": { "status": ["…"] }, … }
```

The JSON holds the stored name. A name that is not in the list is a `422` that names
the field, and the [OpenAPI](openapi.md) document lists the allowed names. To
describe the enum yourself, implement `OpenApiSchema` for it; yours is then used.

---

## Nested serializers

`nested` embeds another serializer by walking a loaded foreign key. The field's
type is the child serializer:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Comment)]
pub struct CommentSerializer {
    pub id: Auto<i64>,
    pub body: String,
    #[serializer(nested)]               // reads the loaded `author` FK
    pub author: AuthorBrief,
}
```

The FK must already be loaded (via `select_related` / an eager fetch). A
nullable `Option<ForeignKey<T>>` goes into an `Option<Child>` field and a NULL
renders as `null`. If it
**wasn't** loaded, the field falls back to `Default::default()` rather than
panicking — production degrades gracefully on a missing prefetch. In tests, use
`#[serializer(nested(strict))]` to turn that fallback into a panic so a dropped
prefetch is caught. Point at a differently-named FK with `source`:

```rust
#[serializer(nested, source = "owner")]
pub author: AuthorBrief,
```

Nested fields are **read-only** in the output shape — writable nested objects
aren't supported yet (see [limits](#tweaks-and-current-limits)).

---

## Collections (`many`)

For one-to-many or M2M children, `many = ChildSerializer` declares a `Vec<…>`
field. Because the M2M/related accessor is async, the macro can't auto-load it;
it initialises the vec empty and emits a `set_<field>(&[ChildModel])` helper you
call after fetching the children:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostWithTags {
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(many = TagBrief)]
    pub tags: Vec<TagBrief>,
}

// usage
let tag_ids: Vec<i64> = post.tags_m2m().all(&pool).await?;   // ids, not rows
let tags = Tag::find_many(tag_ids, &pool).await?;
let mut s = PostWithTags::from_model(&post);
s.set_tags(&tags);                       // generated setter, named set_<field>
let json = s.to_value();
```

### Change the links too: `many(writable)`

A many-to-many relation is like stickers on a box: one box has many stickers,
one sticker design sits on many boxes. `many(writable)` lets a client say which
stickers a box has. The body holds the **keys** of the linked rows, and the
answer shows them the same way.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Service)]
pub struct ServiceSerializer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    pub name: String,
    #[serializer(many(writable))]
    pub methods: Vec<i64>,
}
```

The field is a `Vec` of the target's key: `i64`, `i32`, `String` or `Uuid`. Its
name is the name of the `m2m(...)` relation on the model; use `source = "..."`
for another name. `requires_perm` and `write_only` work here too. Only a
ViewSet reads and stores the links. See
[ViewSets](viewsets.md#many-to-many-links-in-the-body-manywritable) for the rules.

---

## Slug related fields

`slug = "name"` flattens a relation: instead of an FK id or a full
nested object, emit a single named field pulled from the loaded parent.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(slug = "name", source = "author")]   // author.name as a flat field
    pub author_name: String,
}
```

Like nested, it reads from a loaded FK and falls back to the default when
unloaded; a NULL `Option<ForeignKey<T>>` renders `null` in an `Option` field.
It's display-only (not writable).

---

## Validation

Three layers, all surfacing as `rustango::forms::FormErrors` (and, on a ViewSet
write, a `422` with the field-keyed messages in `details`). They run in this order: declarative constraints,
then per-field validators, then the cross-field hook.

**Declarative constraints (auto-inherited).** `max_length`, `min_length`, `min`,
and `max` are field attributes — and when you omit them a field
**inherits the model's** `max_length` / `min` / `max` / `choices`. So a
`#[rustango(max_length = 200)]` column is length-checked with no serializer
attribute at all. They're checked on every writable field, turning would-be
database-constraint `500`s into friendly `422`s:

```rust
#[serializer(model = Widget)]
struct WidgetSerializer {
    pub code: String,               // inherits the model's max_length
    #[serializer(max_length = 4)]   // overrides the model's bound
    pub note: String,
    pub priority: i64,              // inherits the model's min / max
    pub status: String,             // inherits the model's choices
}
```

The messages are fixed: `"Ensure this value has at most N characters."`,
`"Ensure this value has at least N characters."`, `"Ensure this value is ≥ N."` /
`"≤ N"`, and `"Select a valid choice."` for a non-empty value outside `choices`.
An empty string on a choice field that is not `blank` fails the model's own check
instead: ``"`` is not one of: draft, published"``. (`min_length` is serializer-only;
`choices` is inherited from the model — there's no `choices` attribute.)

**Per-field** (custom) — declare `validate = "fn"` and write
`fn(value: &FieldType) -> Result<(), String>`:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    #[serializer(validate = "title_min_3")]
    pub title: String,
    pub body: String,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 { Err("title must be at least 3 chars".into()) } else { Ok(()) }
    }
}
```

The derive generates a `validate(&self)` that runs each per-field validator and
collects failures into a `FormErrors` keyed by field name.

**Cross-field** — add `#[serializer(validate = "cross_validate")]` on the
struct and write `fn cross_validate(&self) -> Result<(), FormErrors>`. It runs
last, and its errors merge with the field errors. Use this hook, not a
hand-written inherent `fn validate(&self)`: a ViewSet calls the trait's
`validate`, so it never sees an inherent one.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post, validate = "cross_validate")]
pub struct PostSerializer {
    pub title: String,
    pub body: String,
}

impl PostSerializer {
    fn cross_validate(&self) -> Result<(), rustango::forms::FormErrors> {
        let mut errors = rustango::forms::FormErrors::default();
        if self.title.is_empty() {
            errors.add("title", "title cannot be empty");          // field error
        }
        if self.body.starts_with(&self.title) {
            errors.add_non_field("body must not repeat the title"); // object-level error
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}
```

`FormErrors` separates **field** errors (`add(field, msg)`, a
`HashMap<String, Vec<String>>`) from **non-field** errors
(`add_non_field(msg)`). Inspect with `.fields()`, `.non_field()`, `.get(field)`,
`.is_empty()`, and combine with `.merge(other)`. Beyond the declarative
constraints above (`max_length` / `min_length` / `min` / `max` / inherited
`choices`), custom rules are plain functions — there's no `email`/regex magic,
which keeps custom validation explicit and testable. Outside a ViewSet the
framework doesn't render the field map for you. `?` into a `RustangoError`
answers `422`, but with the errors as one text message. For the
`{field: [msgs]}` shape a ViewSet returns, build the `422` body yourself from
`.fields()` and `.non_field()`.

On a partial update (`PATCH`) a ViewSet calls `validate_patch` instead: field
rules run only on the keys the body sends, and the cross-field hook sees the
stored row with those keys laid over it.

**A check that asks the database** — `validate` cannot run a query. `validate_in` can: it
is an `async fn` that runs in the write's transaction, after the plain checks passed.

```rust
use rustango::api::serializer::ValidateCtx;
use rustango::http::api_errors::ApiError;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post, validate_in = "title_is_free")]
pub struct PostIn { pub title: String }

impl PostIn {
    async fn title_is_free(&self, ctx: &mut ValidateCtx<'_>) -> Result<(), ApiError> {
        let mut same = Post::objects().where_(Post::title.eq(self.title.clone()));
        if let Some(SqlValue::I64(id)) = ctx.key() {
            same = same.where_(Post::id.ne(*id)); // the row itself does not count
        }
        let found = same.count_on(ctx.tx()).await;
        match found.map_err(|e| ApiError::internal(e.to_string()))? {
            0 => Ok(()),
            _ => Err(ApiError::validation("invalid input")
                .with_details(serde_json::json!({ "title": ["is already taken"] }))),
        }
    }
}
```

```text
POST /api/posts {"title": "Hello"}
422 { "error": "validation_failed", "details": { "title": ["is already taken"] }, … }
```

- It runs for create, bulk create, PUT and PATCH of a ViewSet. On a PATCH, `self` is the
  stored row with the sent changes.
- `ctx.tx()` is the transaction, `ctx.key()` the changed row's key (`None` on a create),
  and `ctx.parts()`, `ctx.user_id()` and `ctx.is_superuser()` tell who asks.
- Keep the unique constraint in the database too: two requests may check at the same
  moment, and only the database sees both.

---

## Unique-together validation

To check before saving that a candidate row won't collide on a multi-column
unique index, call `check_unique_together` (it takes a `&Pool`, or an open
`&mut PoolTx` to check inside the write's transaction, last; it works on every backend):

```rust
use std::collections::HashMap;
use rustango::core::SqlValue;
use rustango::api::serializer::check_unique_together;

let mut values: HashMap<&'static str, SqlValue> = HashMap::new();
values.insert("org_id",  SqlValue::I64(self.org_id));
values.insert("user_id", SqlValue::I64(self.user_id));

// None on insert; Some(&pk) on update so the row doesn't clash with itself.
check_unique_together(Membership::SCHEMA, &values, None, &pool).await?;
```

It walks the model's declared multi-column unique indexes and returns
`Err(FormErrors)` with a non-field error per collision
(`"The fields a, b must be unique together."`). Single-column `unique` is left
to the insert's conflict handling; partial (`unique_when`) indexes are skipped.
A constraint with a column missing from `values`, or set to `SqlValue::Null`,
is skipped too, since a NULL never collides. A failed query returns `Err`
rather than "no collision".

---

## Hyperlinked output

For a hyperlinked shape (resource URLs instead of bare ids), two helpers
post-process the JSON:

```rust
use rustango::api::serializer::{hyperlink_url, hyperlinked_to_value};
use std::collections::HashMap;

let base = PostSerializer::from_model(&post).to_value();

let mut fk_templates = HashMap::new();
fk_templates.insert("author_id", "/api/users/{pk}");

let out = hyperlinked_to_value(base, "/api/posts/{pk}", "id", &fk_templates);
// → { "url": "/api/posts/42", "author_id_url": "/api/users/7", "id": 42, ... }
```

`hyperlink_url(template, &pk)` replaces every `{pk}`, encoded as one path segment;
`hyperlinked_to_value` adds a top-level `url` plus a `<fk>_url` per template
(null FK → null URL). The original id/`<fk>_id` keys are kept (remove them after
if you want them gone).

---

## Serializing lists

`many_to_value(&models)` returns a JSON array of serialised objects. ViewSets
wrap a page of them in the standard envelope:

```json
{ "count": 100, "page": 1, "page_size": 20, "last_page": 5, "results": [ { … }, { … } ] }
```

(That's the default page-number envelope; see [Pagination](viewsets.md#pagination)
for the cursor and limit/offset shapes.)

---

## Using a serializer with a ViewSet

Wire a serializer into a [ViewSet](viewsets.md) and it drives the whole REST
resource — **output and input**, on every backend (PostgreSQL, MySQL, SQLite):

```rust
#[derive(ViewSet)]
#[viewset(model = Post, fields = "id, title, body", serializer = crate::PostSerializer, ordering = "-published_at")]
pub struct PostViewSet;
// or, on the builder: ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).serializer::<PostSerializer>()…
```

- **Output** — `list` / `retrieve` / `create` / `update` responses render
  through `from_model`, so `source` / `method` / `read_only` / `write_only`
  shape the JSON.
- **Input** — `create` / `update` run the serializer's `validate()` (a failure
  is a `422` with `details` = `{field: [msgs]}`), and only writable fields are
  written — `read_only` / computed fields a client posts are ignored,
  `source`-resolved to the model column.

The ViewSet drives this through three `ModelSerializer` methods the derive
generates: `validate()`, `writable_source_fields()`, and `from_writable_json()`.
See the [ViewSets guide](viewsets.md#the-serializer-marriage-input--output) for
the full behavior and a worked example.

You can also use a serializer **standalone** — map a row and emit its JSON from
any handler:

```rust
let post = Post::objects().find(42, &pool).await?.expect("post 42");
let body = PostSerializer::from_model(&post).to_value();   // shaped JSON
```

---

## Validating in a custom handler

Outside a ViewSet, the serializer derives `serde::Deserialize`, so you can parse
a request body into it, run `.validate()`, and — on success — map the data onto
a model and `save(&pool)`. `from_writable_json()` builds an instance from only
the writable keys (read-only / computed fields default), and `writable_fields()`
/ `writable_source_fields()` tell you which keys are accepted — the same
machinery the ViewSet uses internally.

---

## OpenAPI schemas

With the `openapi` feature on, the derive also emits an `OpenApiSchema` impl:
field types map to JSON-schema types, `Option<T>` becomes nullable-and-not-
required, and `write_only` fields are excluded from the response schema. This is
what feeds the generated API docs — no separate schema to maintain.

> **Deep dive:** [OpenAPI](openapi.md) — turn this schema (plus your ViewSet's
> CRUD paths) into a full OpenAPI 3.1 spec served with Swagger UI / Redoc.

---

## Scaffolding

Generate a serializer skeleton with the manage CLI:

```bash
cargo run -- make:serializer PostSerializer --model Post
```

It writes a starter module you fill in:

```rust
//! Auto-scaffolded by `manage make:serializer PostSerializer`.

use rustango::sql::Auto;
use rustango::Serializer;

use crate::models::Post;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    // A serializer field must match its model field's type exactly.
    // ...
    #[serializer(read_only)]
    pub id: Auto<i64>,
    // pub title: String,
    // #[serializer(source = "body")]   // publish under a different name
    // pub content: String,
}
```

The file goes to `src/post_serializer.rs`; `--model` defaults to `Post`, and an
existing file is never overwritten. Then register the module: `pub mod
post_serializer;` in `src/lib.rs` (or `mod post_serializer;` in `src/main.rs`
when the project has no `lib.rs`). The command prints the line to add.

---

## Permissions, context and prefetch

Two things need the `tenancy` feature. `#[serializer(requires_perm = "codename")]` leaves the field out of the output unless the signed-in user holds the codename, and a write that sends it is a `403`. `#[serializer(method = "fn", context)]` gets a `SerializerContext` with the user and their codenames. Both read the user a ViewSet takes from the request; without `tenancy` there is no such user, so a `requires_perm` field is always hidden and a write that sends it is always `403`, even for a superuser. `context` sees no user either. Use these with a ViewSet on `tenant_router` (see [ViewSets](viewsets.md)).

A `nested` or `many` field reads relations the query already loaded: add `select_related` / `prefetch_related` on the ViewSet (see [ViewSets](viewsets.md)); an unloaded relation renders as `null` or an empty list.

The context also reads the request: `ctx.header("accept-language")`, `ctx.query("expand")` and `ctx.extension::<T>()` (see [ViewSets](viewsets.md#rendering-for-the-caller)).

---

## Renaming and hiding keys with `#[serde(...)]`

The JSON key is the field's name. To write another one, for example `type`, which
is a reserved word in Rust, put `#[serde(rename = "…")]` on the field:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Ticket)]
pub struct TicketSerializer {
    #[serde(rename = "type")] // the JSON says "type", the model column stays `kind`
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")] // no "note" key when it is empty
    pub note: Option<String>,
}
```

`{ "type": "bug" }` is then the output, and also what a ViewSet reads from a
client. The derive understands `rename`, `skip`, `skip_serializing`,
`skip_deserializing` and `skip_serializing_if` on a field, and `rename_all =
"camelCase"` on the struct. They work the same in `to_value()`, in a ViewSet and
in your own `Json(out)`. `source` is the other direction: the field has its own
name, and `source` says which model column fills it.

---

## Tweaks and current limits

A few sharp edges and escape hatches worth knowing:

- **Conditional fields.** There's no runtime field selection (fields are fixed
  at compile time). An `Option<T>` field renders as `null` when empty; add
  `#[serde(skip_serializing_if = "Option::is_none")]` to leave it out.
- **Custom output shape.** For a fully bespoke JSON object, post-process the
  `to_value()` result, or write `impl ModelSerializer` by hand (with your own
  `serde::Serialize`) instead of deriving it.
- **Writable nested objects** aren't supported — `nested` / `many = Child` / `slug`
  fields are output-only. To write a relation, send keys: the foreign key column for
  one row, [`many(writable)`](#change-the-links-too-manywritable) for a list.
- **Built-in validators are length/range/choice only** — `max_length` /
  `min_length` / `min` / `max` (and inherited `choices`) are declarative; other
  rules (`email`, regex, …) are functions you write (see
  [Validation](#validation)).
- **One per-field validator per field.** For multiple rules on a field, combine
  them in that field's function, or add a container `validate = "fn"` hook.
- **The serializer doesn't persist.** Map → validate → hand the data to the ORM;
  there's no `serializer.save()`.

---

## Try it

The minimal serializer ships in the
[`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/src/post_serializer.rs)
example (Step 13 of the getting-started guide). The derive's full behavior — the
field attributes, computed/nested/many fields, and both validation layers — is
covered by the framework's own unit tests (no database needed):

```bash
cd crates/rustango
cargo test --test serializer_derive          # field attrs, method, nested, many, slug, OpenAPI
cargo test --test serializer_cross_validate  # per-field + cross-field validation aggregation
```

---

## See also

- [ViewSets](viewsets.md) — wire a serializer into a JSON CRUD API.
- [HTML views](html-views.md) — the server-rendered alternative to a JSON API.
- [OpenAPI](openapi.md) — a serializer's fields become a component schema.
- [ORM cookbook](orm.md) — the models serializers map from.
