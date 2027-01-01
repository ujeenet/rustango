# OpenAPI

**Rustango** generates an **OpenAPI 3.1** spec for your API and serves it with
Swagger UI / Redoc — no annotations to hand-maintain. Point the generator at the
serializers and ViewSets you already wrote: field schemas come from
`#[derive(Serializer)]`, the CRUD paths come from your ViewSet, and a one-line
router mounts `/openapi.json` + an interactive docs page. When you need full
control, the same types let you hand-build any spec.

[![Rustango OpenAPI: serializer fields become a component schema, the ViewSet becomes CRUD paths, and openapi_router serves /openapi.json + Swagger UI](img/openapi.png)](img/openapi.png)

> **Source:** `rustango::api::openapi` (`OpenApiSpec`, `Schema`, `OpenApiSchema`,
> `PathItem`, `Operation`, `SecurityScheme`, `router::openapi_router`) and
> `ViewSet::openapi_paths` — behind the `openapi` feature (in `batteries`, not in the default set; it brings axum, so
> the viewer router works without `admin`).
>
> **Runnable version:** every snippet below is copied from the tested
> [`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/tests/openapi.rs)
> example — `cargo test -p getting_started_blog --test openapi`. The builder,
> schema, and router types are additionally covered by the framework's own unit
> tests (`crates/rustango/src/api/openapi/`).

> **New to a term here?** *OpenAPI*, *schema*, *serializer*, *ViewSet* — see the
> [glossary](glossary.md).

---

## Table of contents
- [Quick start](#quick-start) — generate + serve in one screen
- [Schemas from serializers](#schemas-from-serializers) · [Paths from ViewSets](#paths-from-viewsets)
- [Serving it](#serving-the-spec-swagger-ui--redoc) · [Hand-building a spec](#hand-building-a-spec)
- [Security schemes](#security-schemes) · [The `Schema` builder](#the-schema-builder)
- [Notes & limits](#notes-and-limits)

---

## Quick start

Generate a component schema from a serializer, CRUD paths from a ViewSet, then
mount the viewer:

```rust
use rustango::core::Model;                  // brings `Post::SCHEMA` into scope
use rustango::api::openapi::{OpenApiSpec, OpenApiSchema, SecurityScheme};
use rustango::api::openapi::router::openapi_router;
use rustango::api::viewset::ViewSet;

let mut spec = OpenApiSpec::new("Blog API", "1.0.0")
    .description("Demo of rustango's OpenAPI generation")
    .server("https://api.example.com", "Production")
    .add_security_scheme("bearerAuth", SecurityScheme::bearer("JWT"))
    .require_security("bearerAuth", [])                  // global default
    .add_schema("Post", PostSerializer::openapi_schema()); // from #[derive(Serializer)]

// CRUD path items straight off the ViewSet:
for (path, item) in ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).openapi_paths("/api/posts", "Post") {
    spec = spec.add_path(path, item);
}

// Mount /openapi.json + /docs (Swagger UI) + /redoc:
let app = axum::Router::new().merge(openapi_router(spec));
```

Visit `/docs` for Swagger UI, `/redoc` for Redoc, or fetch the raw
`/openapi.json` for codegen (`openapi-generator`, `oapi-codegen`, etc.).

---

## Schemas from serializers

With the `openapi` feature on, `#[derive(Serializer)]` also emits an
[`OpenApiSchema`] impl, so any serializer becomes a component schema:

```rust
use rustango::api::openapi::OpenApiSchema;

let schema = PostSerializer::openapi_schema();   // -> rustango::api::openapi::Schema
spec = spec.add_schema("Post", schema);
```

The schema reflects the **API shape**, not the raw table: renamed fields
(`#[serializer(source = "body")]` → `content`), `read_only` / `write_only`
visibility, computed method fields, and nested serializers all carry through.
Field types map automatically:

| Rust field | OpenAPI |
|---|---|
| `i32` / `i64` | `integer` (`int32` / `int64`) |
| `f32` / `f64` | `number` (`float` / `double`) |
| `String`, `&str` | `string` |
| `bool` | `boolean` |
| `Vec<T>` / `[T; N]` | `array` of `T` |
| `Option<T>` | `[T, "null"]`, not required |
| `chrono::DateTime<Utc>` | `string` / `date-time` |
| `chrono::NaiveDate` | `string` / `date` |
| `uuid::Uuid` | `string` / `uuid` |
| `Auto<T>` | same as `T` (server-assigned) |
| `HashMap<String, V>` | `object` with `additionalProperties` |
| `serde_json::Value` | free-form (any) |

For a **custom field type**, implement `OpenApiSchema` once and it works
everywhere that type appears:

```rust
struct Money { cents: i64 }

impl rustango::api::openapi::OpenApiSchema for Money {
    fn openapi_schema() -> rustango::api::openapi::Schema {
        rustango::api::openapi::Schema::integer().description("amount in cents")
    }
}
```

> See the [Serializers guide](serializers.md#openapi-schemas) for the field
> attributes that shape the output.

---

## Paths from ViewSets

`ViewSet::openapi_paths(prefix, schema_ref)` returns the `(path, PathItem)` pairs
for the standard CRUD operations (list, create, retrieve, update, partial update,
delete) and for every extra route you switched on, wired to reference a registered
component schema:

```rust
for (path, item) in ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .filter_fields(&["author_id", "status"])
    .search_fields(&["title", "body"])
    .openapi_paths("/api/posts", "Post")
{
    spec = spec.add_path(path, item);
}
```

It produces `/api/posts` (GET list, POST create) and `/api/posts/{pk}` (GET, PUT,
PATCH, DELETE), and it stays in sync with the ViewSet's configuration:

- **Pagination** → the right query params + list-response envelope for the
  configured style (`page`/`page_size`, `cursor`, or `limit`/`offset`).
- **Filtering / search / ordering** → one `?field=` query param per
  `filter_fields` (with the available `__gt`/`__in`/… lookups described), plus
  `?search=` when configured and `?ordering=` (below).
- **`read_only()`** → the write operations (POST/PUT/PATCH/DELETE) are omitted.
- **Request bodies** → inline schemas of the fields the ViewSet writes: no
  `Auto` id, `read_only` or soft-delete column; `write_only` fields included;
  nothing required on PATCH. Responses reference the registered schema. A field
  the server always sets is left out: the parent's key under `.nested_under(..)`, the
  column of `OwnedBy`, and what your own filter backend names in `pinned_fields`. Other
  pins still show, and may show required; the server ignores the body's value, or
  refuses it with `strict_bodies(true)`. A `choices` or `text_enum` field
  carries an `enum` of its stored names (an enum's aliases are not listed).
- **Bodies and errors** → create, PUT and PATCH accept JSON bodies (urlencoded
  too with `accept_forms()`) and document `503` for a lost conflict,
  `422 validation_failed`, `400` for a malformed body, `413` for one too large and `415` for another type. The create operation describes the bulk array form
  in its text (the schemas stay one row). List documents a `400` when its
  filters can refuse a value; retrieve and DELETE document `400` for a
  malformed pk.
- **Error bodies** → each error response has the schema of the framework's error JSON:
  `error`, `message`, `status` and sometimes `details`. If your app answers in another
  [error format](api-conventions.md#one-error-format), say so:
  `.openapi_error_format(ErrorFormat::ProblemDetails)`. A custom format's errors have no
  schema. Of your own actions, only the `401`, `403` and `429` have one.
- **Gates** → `403` (and `401` with `tenancy`) on an action with permission
  codenames, and `429` with `Retry-After` on an action with a throttle.
- **A serializer per action** → list rows reference `<Name>List` when the list has
  its own serializer, everything else `<Name>`. `vs.openapi_schemas("Post")` gives
  the names with their schemas; pass each to `add_schema`.
- **Your own actions** → each `detail_action` and `list_action` gets its own path,
  such as `/api/posts/{pk}/publish` ([example](#your-own-actions-in-the-document)).
- **Bulk delete** → `.bulk_destroy(max)` adds a `DELETE` on the collection with the
  `id__in` parameter and `max` in its text. The JSON array body is only named in the
  text, because many tools refuse a body on `DELETE`.
- **Rows under a parent** → with `.nested_under(..)` pass the prefix with its `{..}`
  part, the same as at mount. The parent's key becomes a path parameter, and every
  route lists the parent's `404`.
- **Other keys** → `.lookup_field("slug")` types `{pk}` from that field;
  `.upsert_on_put()` adds a `201` to `PUT`; `.singleton()` gives one path, the prefix
  itself, with no list and no `{pk}`.
- **A short list** → `.unpaged(n)` drops the page parameters.
- **Many-to-many keys** → a `many(writable)` field is an array of keys in the bodies,
  never required.
- **Envelope** → `.envelope(..)` is described on every success response: the
  body under its key, each constant as an `enum` of one value.
- **List params** → `.page_size_param(name)` is listed under its new name;
  `page_size` names the real `max_page_size` cap.
  `?ordering=` is listed on every ViewSet except cursor-paginated ones, which
  always sort by the cursor column. Binary fields are `format: hex`, as the
  server reads and writes them.
- **Path param** → `{pk}` typed from the model's primary key; `.pk_param(name)`
  renames it.
- **`operationId`** → `list_post`, `create_post`, `retrieve_post`, `update_post`,
  `partial_update_post`, `destroy_post` (action + the snake-cased schema name). An
  action named `publish` is `publish_post`; a bulk delete is `bulk_destroy_post`. An
  action name on several methods puts the method first: `get_report_post`,
  `post_report_post`.

### Your own actions in the document

The framework cannot guess what your handler reads and answers. Tell it with
`.request::<T>()` and `.response::<T>()`; `T` is any type with an `OpenApiSchema`,
such as a serializer:

```rust
use axum::http::Method;
use rustango::api::viewset::{DetailCtx, HookError, RouteAction, ViewSet};

let posts = ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    .permissions_for_model::<Post>()
    .detail_action(
        RouteAction::new("rename", Method::POST)
            .perms(["post.change"])
            .request::<RenameBody>()
            .response::<PostSerializer>(),
        rename_post,
    );
for (path, item) in posts.openapi_paths("/api/posts", "Post") {
    spec = spec.add_path(path, item); // also /api/posts/{pk}/rename
}
```

Without them the action is still listed, but with no body shapes. An action also
lists its `400`, a `404` when it works on one row, and the `401`, `403` and `429` its
codenames and throttle can give.

> The ViewSet itself is documented in the [ViewSets guide](viewsets.md).

---

## Serving the spec (Swagger UI / Redoc)

`openapi_router(spec)` mounts three routes:

| Route | Serves |
|---|---|
| `GET /openapi.json` | the spec as JSON (`application/json`) |
| `GET /docs` | Swagger UI (interactive try-it-out) |
| `GET /redoc` | Redoc (clean three-pane reference) |

```rust
let app = axum::Router::new()
    .merge(PostViewSet::router("/api/posts", pool.clone()))
    .merge(openapi_router(spec));        // adds /openapi.json, /docs, /redoc
```

The viewer pages are tiny HTML shells that load Swagger UI / Redoc from a CDN
(`unpkg` / `jsdelivr`), each pinned to an exact version with a Subresource
Integrity hash — no JS is bundled into **Rustango**. They fetch the spec next to
themselves, so you can nest the router under any prefix. For an air-gapped
deployment, write `spec.to_json()` to a file at startup and self-host the viewer
assets from your own static dir.

---

## Hand-building a spec

When your API isn't ViewSet-shaped, build the spec directly — the same types,
full OpenAPI 3.1 fidelity:

```rust
use rustango::api::openapi::{OpenApiSpec, PathItem, Operation, Response, Parameter, Schema};

let spec = OpenApiSpec::new("My API", "1.0.0")
    .description("Customer-facing public API")
    .add_schema("Post", Schema::object()
        .property("id", Schema::integer())
        .property("title", Schema::string())
        .required(["id", "title"]))
    .add_path("/posts/{id}", PathItem::new()
        .parameter(Parameter::path("id", Schema::integer()))
        .get(Operation::new()
            .summary("Get a post")
            .operation_id("get_post")
            .tag("posts")
            .response("200", Response::new("OK")
                .json_content(Schema::ref_("Post")))
            .response("404", Response::new("not found"))));

let json = spec.to_json();   // pretty-printed OpenAPI 3.1
```

`OpenApiSpec` also takes `.contact(...)`, `.license(...)`, `.add_tag(...)`, and
multiple `.server(...)` entries. `Operation` adds `.description`, `.parameter`,
`.request_body(RequestBody::json(..) / ::form(..))` and `.deprecated()`;
`Parameter` has `path` / `query` / `header` constructors; `Response` adds
`.header(name, schema)`.

---

## Security schemes

Declare how the API authenticates, then require a scheme globally (per-operation
overrides win):

```rust
use rustango::api::openapi::SecurityScheme;

let spec = OpenApiSpec::new("API", "1.0")
    .add_security_scheme("bearerAuth", SecurityScheme::bearer("JWT"))
    // Framework API keys arrive as `Authorization: Bearer <prefix>.<secret>`.
    .add_security_scheme("apiKey", SecurityScheme::bearer("ApiKey"))
    .require_security("bearerAuth", []);     // default for every operation
```

Helpers: `SecurityScheme::bearer(fmt)`, `basic()`, `api_key_header(name)`,
`api_key_query(name)`, `oauth2_authorization_code(auth_url, token_url, scopes)`.
On an `Operation`, `.no_security()` marks a public endpoint and
`.require_security(scheme, scopes)` overrides the global default. These line up
with **Rustango**'s own auth (see the [Security guide](security.md#authenticating-users)):
JWT → `bearer`, API keys → `bearer` (sent as `Authorization: Bearer`, not
`X-API-Key`), OAuth2 → `oauth2`.

---

## The `Schema` builder

`Schema` is a fluent JSON-Schema (OpenAPI 3.1 subset) builder:

```rust
Schema::object()
    .property("id", Schema::integer())                       // int64
    .property("email", Schema::email())                      // string/email
    .property("status", Schema::string().enum_(["draft", "published"]))
    .property("tags", Schema::array_of(Schema::string()))
    .property("created", Schema::datetime().nullable())
    .required(["id", "email"]);
```

Type constructors: `string` · `integer` / `int32` · `number` · `boolean` ·
`object` · `array_of(..)` · `any_object` · `datetime` / `date` / `time` · `uuid`
· `decimal` · `binary` · `email` · `uri` · `ref_("Name")`. Modifiers:
`.property`, `.required`, `.nullable`, `.enum_`, `.format`, `.description`,
`.example`, `.default_value`, `.min_length` / `.max_length`, `.minimum` /
`.maximum`.

---

## Notes and limits

- **It's OpenAPI 3.1** (`"openapi": "3.1.0"`), which aligns with JSON Schema
  2020-12 — most modern tooling consumes it directly. **Adding a QUERY
  operation bumps the spec to `3.2.0`**, because that is the version which
  defines the method: `PathItem::query` sets it on the whole document. If your
  tooling only reads 3.1, that is the one thing that will change the version
  out from under it — see [query-method](query-method.md).

  A ViewSet mounts a QUERY route but **does not describe it by default**, so
  the generated document stays 3.1.0. Opt in when your toolchain reads 3.2:

  ```rust,ignore
  ViewSet::for_model(Post::SCHEMA, &["id", "title"]).openapi_query(true)
  ```

  The route is served either way; the flag only decides whether the document
  mentions it, and therefore which version the document has to declare.
- **The viewer router needs only `openapi`** (it brings axum), not `admin`:
  `axum::Router::new().merge(openapi_router(spec))` serves `/openapi.json`,
  `/docs` and `/redoc` for hand-written routes.
- **Viewers load from a CDN** — fine for internal/dev docs; self-host the assets
  for offline or CSP-locked deployments. A nonce in your policy is put on their tags.
- **`openapi_paths` covers what the ViewSet serves**: CRUD, actions, bulk delete and
  nested routes. Endpoints you wrote by hand you add with `add_path` (hand-building
  section above).
- Regenerate client SDKs from `/openapi.json` in CI so they never drift from the
  server.
