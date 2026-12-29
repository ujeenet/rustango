# ViewSets — CRUD REST APIs

> **Watch the demo:** [A REST API in 9 minutes](https://www.youtube.com/watch?v=hYv0H3bJNDs): a model, a serializer and a ViewSet, a bulk create, filters, search, ordering and pages, partial updates, JSON errors, and writes behind a signed token.

A ViewSet turns a model into a full REST resource — endpoints to **list,
create, read, update and delete** records — from one declaration.

> **New to REST APIs?** This guide assumes you know what an *endpoint*, an *HTTP
> verb* (GET / POST / …) and a *JSON request and response* are. If any of those
> are fuzzy, the [glossary](glossary.md#web-api-basics) is a five-minute primer —
> read it first, then come back here.

Pair a ViewSet with a [serializer](serializers.md) — the piece that shapes your
JSON — and it guards **both directions** at once: the serializer formats every
**response** (rename, hide, compute or nest fields) *and* governs every
**request** (it validates incoming data and silently ignores fields a client
shouldn't be allowed to set). Rejected input comes back as a JSON object keyed
by field name. It all works the same on PostgreSQL, MySQL and SQLite.

This guide is tutorial-first: we **build a complete REST blog API** end to end —
scaffolding, models, a serializer, the ViewSet, all six CRUD endpoints, input
validation, filtering/search/pagination, and tests — then the rest of the page
is a reference for every knob.

[![A Rustango ViewSet wired to a serializer: one #[viewset(serializer = …)] block gives typed JSON output and validated input across the six CRUD routes](img/viewsets.png)](img/viewsets.png)

> **Source:** `rustango::api::viewset` (`ViewSet`, `#[derive(ViewSet)]`, the
> `#[viewset(...)]` options + the `for_model` builder) — gated on `admin` **or** `tenancy`. Within it, `.serializer::<S>()` needs `serializer`, `tenant_router()` / `OwnedBy` need `tenancy`, and the QUERY action needs `admin`.
>
> **Runnable version:** the blog built here mirrors the tested, compilable
> [`getting_started_blog`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/getting_started_blog)
> example (its `Post` / `PostSerializer` / `PostViewSet`), and every behavior is
> pinned by the framework's own live tests — `crates/rustango/tests/viewset_*.rs`
> (notably `viewset_serializer_render_sqlite_live` and
> `viewset_serializer_input_sqlite_live`).

---

## Table of contents
- [API views vs HTML views](#api-views-vs-html-views) — JSON for clients, or HTML pages?
- [Build a REST blog API](#build-a-rest-blog-api) — the full walkthrough
- [The serializer marriage: input + output](#the-serializer-marriage-input--output) · [A serializer per action](#a-serializer-per-action) · [Many-to-many links](#many-to-many-links-in-the-body-manywritable)
- [The two ways to define a ViewSet](#the-two-ways-to-define-a-viewset)
- [The CRUD endpoints](#the-crud-endpoints) · [Choosing which to expose](#choosing-which-operations-to-expose)
- [`#[viewset(...)]` reference](#viewset-attribute-reference) · [Builder reference](#builder-reference)
- [Filtering, search & ordering](#filtering-search-and-ordering) · [Pagination](#pagination)
- [Validation](#validation) · [Permissions & throttling](#permissions-and-throttling) · [Custom actions](#custom-actions-beyond-crud)
- [Write hooks](#run-your-own-code-when-a-row-is-saved-write_hooks) · [Lookup field, upsert, singleton](#find-a-row-by-another-field-create-by-put-one-row-per-user)
- [Nested routes](#nested_under-rows-under-a-parent-row) · [Bulk delete](#bulk_destroy-delete-many-rows-at-once)
- [Mounting](#mounting) · [Backends](#backend-support)

---

## API views vs HTML views

Before the tutorial, one fork in the road. **Rustango** has two ways to turn a
model into endpoints, and a ViewSet is one of them:

- A **ViewSet** (this guide) is an **API view** — it speaks **JSON**, for
  frontend frameworks, mobile apps, and other services.
- A **template view** ([HTML views](html-views.md)) is an **HTML view** — it
  renders **server-side pages** through Tera, for browsers and server-rendered
  sites.

Same model underneath; what differs is what comes out and who's calling.

| | **API view** — ViewSet (here) | **HTML view** — [template views](html-views.md) |
|---|---|---|
| Module | `rustango::api::viewset` | `rustango::templates::views` |
| Sends back | **JSON data** | a **server-rendered HTML page** |
| Built for | SPAs, mobile, other services | browsers, server-rendered sites, admin-style CRUD |
| A "create" | `POST` JSON → `201` + the object | `POST` a form → `303` redirect (Post/Redirect/Get) |
| On bad input | `400` [`ApiError`](#error-response-shapes); serializer errors `422`, fields in `details` | re-render the form with the errors shown |
| A "list" is | a paginated JSON envelope | a loop over rows in your template |
| Usually authed by | tokens / JWT / API keys | session cookies |

Pick per resource — and you can mount **both on the same model** (a public JSON
API *and* internal CRUD pages). The rest of this guide is the JSON/API side; for
the HTML side see [HTML views — server-rendered pages](html-views.md).

---

## Build a REST blog API

We'll build a blog with two models — `Author` and `Post` — and expose `Post` as
a REST resource at `/api/posts` whose JSON shape and validation are driven by a
serializer. By the end you can `curl` every CRUD verb and watch the serializer
shape output and reject bad input.

This walkthrough assumes a project created with `cargo rustango new myblog`
(see [Getting Started](getting-started.md) for project setup and the database).
Every step is a real command or file.

### Step 1 — Create the blog app

Apps are self-contained feature modules:

```bash
cargo run -- startapp blog
```

That writes `src/blog/{mod,models,views,urls,tests}.rs` and wires the module
into `src/lib.rs` + the `urls::api()` aggregator.

### Step 2 — Define the models

`src/blog/models.rs` — an `Author` and a `Post` (a foreign key links them):

```rust
use rustango::{Auto, Model};
use chrono::{DateTime, Utc};

#[derive(Model, Clone, Debug)]
#[rustango(table = "authors", display = "name")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 120)]
    pub name: String,
    #[rustango(max_length = 200)]
    pub email: String,
}

#[derive(Model, Clone, Debug)]
#[rustango(table = "posts", display = "title", index("status, published_at"))]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,

    #[rustango(max_length = 200)]
    pub title: String,

    pub body: String,

    #[rustango(max_length = 20, default = "'draft'")]
    pub status: String,                       // draft | published | archived

    #[rustango(fk = "authors", on = "id")]
    pub author_id: i64,

    #[rustango(auto_now_add)]
    pub published_at: Auto<DateTime<Utc>>,
}
```

### Step 3 — Migrate

Generate and apply the migration (engine v2; a MariaDB project on engine v1 runs `makemigrations` + `migrate`):

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
```

### Step 4 — Scaffold the serializer

The serializer defines the request/response contract. Generate the skeleton:

```bash
cargo run -- make:serializer PostSerializer --model Post
```

Then fill it in. This one exercises the whole input+output surface — a rename,
a computed read-only field, a read-only server field, and a field validator:

```rust
// src/blog/post_serializer.rs
use rustango::{Auto, Serializer};
use chrono::{DateTime, Utc};
use crate::blog::models::Post;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,

    #[serializer(validate = "title_min_3")]   // input: reject titles < 3 chars
    pub title: String,

    #[serializer(source = "body")]            // JSON key `content`, column `body`
    pub content: String,

    pub status: String,
    pub author_id: i64,

    #[serializer(method = "summary")]         // output: computed, never written
    pub summary: String,

    #[serializer(read_only)]                  // output: shown, ignored on write
    pub published_at: Auto<DateTime<Utc>>,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 {
            Err("title must be at least 3 characters".into())
        } else {
            Ok(())
        }
    }
    fn summary(p: &Post) -> String {
        p.body.chars().take(80).collect::<String>()
    }
}
```

The generator writes `src/post_serializer.rs`: move it to `src/blog/post_serializer.rs`
and add `pub mod post_serializer;` to `src/blog/mod.rs`.

Note we only wrote one validator (`title_min_3`); the fields also **inherit the
model's constraints** automatically — `title` is length-checked against the
model's `max_length = 200`, and a `choices`/`min`/`max` column would be checked
too, all returning friendly `422`s on write. Add `max_length` / `min_length` /
`min` / `max` serializer attributes to override a field's bound. (See the
[serializers guide](serializers.md#validation) for the full validation story.)

### Step 5 — Scaffold the ViewSet and wire the serializer

```bash
cargo run -- make:viewset PostViewSet --model Post
```

Edit it to declare the resource and **wire the serializer with the `serializer`
attribute** — that one line turns on serializer-driven output *and* input:

```rust
// src/blog/post_view_set.rs
use rustango::ViewSet;

use crate::blog::models::Post;

#[derive(ViewSet)]
#[viewset(
    model         = Post,
    fields        = "id, title, body, status, author_id, published_at",
    serializer    = crate::blog::post_serializer::PostSerializer,
    filter_fields = "author_id, status",
    search_fields = "title, body",
    ordering      = "-published_at",
    page_size     = 20,
    allow_anonymous,
)]
pub struct PostViewSet;
```

The generator writes `src/post_view_set.rs`, starting `read_only` and importing
`Post` from `crate::blog::models`. It also declares the module in `src/lib.rs` and mounts it
in `src/main.rs`. Move the file to `src/blog/post_view_set.rs` as shown, move
`pub mod post_view_set;` to `src/blog/mod.rs`, and take the new `.nest_with("/api", …)` out of
`src/main.rs`.

> `fields` is required: it is the write allow-list, so a body cannot set any
> other column (say `author_id` on a model that should own it). A serializer
> narrows it further; it never widens it.

### Step 6 — Mount the routes

`startapp` already merged `blog::urls::api()` into `urls::api()`. Leave that
one alone: it takes no pool. Generate the app's pool-taking composer instead
with `cargo run -- make:api_routes blog`, and fill in `src/blog/api_routes.rs`:

```rust
// src/blog/api_routes.rs
use axum::Router;
use rustango::sql::Pool;

pub fn api(pool: Pool) -> Router<()> {
    Router::new()
        .merge(crate::blog::post_view_set::PostViewSet::router("/posts", pool))
}
```

Add `pub mod api_routes;` to `src/blog/mod.rs`. Then mount it in `src/main.rs`,
after `.api(urls::api())`, where the `Cli` hands it the server's pool:
`.nest_with("/api", |pool| myblog::blog::api_routes::api(pool))`. The ViewSet
now answers at `/api/posts`. Nest the `/api` prefix once: a ViewSet path that
repeats it would serve `/api/api/posts`.

### Step 7 — Run it and exercise every endpoint

Posts point at an author (`author_id` is a foreign key), so load one first.
Save this as `fixtures/authors.json`:

```json
[{"model": "Author", "pk": 1, "fields": {"name": "Ada", "email": "ada@example.com"}}]
```

```bash
cargo run -- loaddata fixtures/authors.json
cargo run            # listening on http://127.0.0.1:8080
```

**Create** (`POST`). The serializer validates first, then writes only the
fields it accepts:

```bash
# happy path — note `content` (the renamed `body`) on the way in
curl -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"Hello Rustango","content":"First post body.","status":"published","author_id":1}'
```
```json
{
  "id": 1,
  "title": "Hello Rustango",
  "content": "First post body.",
  "status": "published",
  "author_id": 1,
  "summary": "First post body.",
  "published_at": "2026-01-02T12:00:00Z"
}
```
The response is the **serializer's** shape: `body` came back as `content`, the
computed `summary` appeared, and `published_at` (read-only, server-set) is
present.

**Validation rejects bad input** with a `422` — field-keyed arrays of messages
under `details`:

```bash
curl -i -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"hi","content":"x","author_id":1}'
# HTTP/1.1 422 Unprocessable Entity
# {"error":"validation_failed","message":"invalid input","status":422,
#  "details":{"title":["title must be at least 3 characters"]}}
```

**Read-only / computed fields a client posts are ignored** — they can't inject
`published_at` or `summary`:

```bash
curl -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"Sneaky","content":"x","author_id":1,"published_at":"1999-01-01T00:00:00Z","summary":"hax"}'
# → published_at is the server value, not 1999; summary is recomputed from body.
```

**List** (`GET`) — paginated, each row in the serializer's shape:

```bash
curl localhost:8080/api/posts
```
```json
{ "count": 1, "page": 1, "page_size": 20, "last_page": 1, "results": [ { "id": 1, "title": "Hello Rustango", … } ] }
```

**Retrieve / update / partial-update / delete:**

```bash
curl localhost:8080/api/posts/1                       # retrieve  → 200
curl -X PUT   localhost:8080/api/posts/1 -H 'content-type: application/json' \
     -d '{"title":"Edited","content":"new body","status":"published","author_id":1}'   # full update → 200
curl -X PATCH localhost:8080/api/posts/1 -H 'content-type: application/json' \
     -d '{"title":"Just the title"}'                   # partial update → 200 (other fields untouched)
curl -X DELETE localhost:8080/api/posts/1              # destroy → 204
```

`PATCH` validation runs on what you send; read-only fields stay at their server
value even if posted.

### Step 8 — Filter, search, order, paginate

All on the list endpoint, no extra code (you declared the fields in Step 5):

```bash
curl 'localhost:8080/api/posts?status=published&author_id=1'      # filter
curl 'localhost:8080/api/posts?status__in=published,archived'     # lookup
curl 'localhost:8080/api/posts?search=rustango'                   # search title+body
curl 'localhost:8080/api/posts?ordering=title'                    # sort (asc)
curl 'localhost:8080/api/posts?page=2&page_size=10'               # paginate
```

### Step 9 — Test it

The framework ships an in-process test client — assert on real HTTP responses
without booting a server:

```rust
// tests/post_api.rs
use myblog::blog::models::Author;
use myblog::blog::post_view_set::PostViewSet;
use rustango::sql::Pool;
use rustango::testkit::client::TestClient;
use rustango::Auto;
use serde_json::json;

/// The router, and a fresh author for the posts to point at (`author_id`
/// is a foreign key, so an id with no row fails the insert).
async fn app() -> (TestClient, i64) {
    // `cargo test` does not read `.env`; load it as main.rs does.
    rustango::env::load_dotenv();
    // `connect_from_env` reads `DB_*` or `DATABASE_URL`, so the
    // same test runs against sqlite, Postgres or MySQL.
    let pool = Pool::connect_from_env().await.unwrap();
    let mut author = Author {
        id: Auto::default(),
        name: "Test author".into(),
        email: "author@example.com".into(),
    };
    author.save(&pool).await.unwrap();
    let author_id = *author.id.get().unwrap();
    (TestClient::new(PostViewSet::router("/api/posts", pool)), author_id)
}

#[tokio::test]
async fn rejects_short_title() {
    let (client, author_id) = app().await;
    let res = client.post("/api/posts")
        .json(&json!({"title":"hi","content":"x","author_id":author_id}))
        .send().await;
    assert_eq!(res.status, 422);
    assert!(res.json_value()["details"]["title"].is_array());   // field-keyed error shape
}

#[tokio::test]
async fn create_then_list() {
    let (client, author_id) = app().await;
    let created = client.post("/api/posts")
        .json(&json!({"title":"Hello","content":"b","status":"published","author_id":author_id}))
        .send().await;
    assert_eq!(created.status, 201);
    let list = client.get("/api/posts").send().await;
    assert!(list.json_value()["results"].is_array());
}
```

```bash
cargo test --test post_api
```

That's a complete, validated REST resource. The rest of this page is the
reference behind each step.

---

## The serializer marriage: input + output

Wiring a serializer (via `serializer = …` on the derive, or `.serializer::<S>()`
on the builder) changes **both** directions. It works on PostgreSQL, MySQL and
SQLite alike.

### Output — responses render through the serializer

`list`, `retrieve`, `create` and `update` responses are produced by
`S::from_model(&row)`, so the serializer's overrides shape the JSON:

| Serializer field | Effect on the response |
|---|---|
| `#[serializer(source = "body")]` | column `body` is emitted under the field's name (e.g. `content`) |
| `#[serializer(method = "fn")]` | a computed field appears (from `Self::fn(&model)`) |
| `#[serializer(read_only)]` | included in output |
| `#[serializer(write_only)]` | **omitted** from output |

### Related rows: `select_related` and `prefetch_related`

A `nested` or `slug` field needs its FK row, a `many` field its child rows.
Name them on the builder and the list, retrieve and write responses load them:

```rust
let router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "author"])
    .serializer::<PostOut>()
    .select_related(&["author"])            // FK, joined in the same query
    .prefetch_related(&["tags", "comments"]) // M2M / reverse FK, one query each
    .router("/api/posts", pool);
```

A page costs the same queries for 3 rows as for 100: the page, its count, and
one per prefetched relation. A `many` field fills from the relation its name
(or `source`) names; `prefetch_related_filtered("comments", qs)` reads the
children through your own `QuerySet` (filtered, ordered).

Related rows stay inside their own model's scopes: a soft-deleted parent or a
row a queryset scope hides is not loaded, so its field renders as its default
(an empty list for `many`). A related table with a `"view"` hook panics at
mount, unless `skip_object_permissions()`. Fields not loaded render as their
default too; a `nested(strict)` one renders `null`.

### A serializer per action

A list often needs less than a detail page: a menu shows the name of a dish, the
recipe shows everything. Give each action its own serializer:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostRow { pub id: i64, pub title: String }            // the menu

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostFull { pub id: i64, pub title: String, pub body: String } // the recipe

ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .serializer::<PostFull>()       // every action without its own
    .list_serializer::<PostRow>()   // the list only
    .tenant_router("/api/posts");
```

```text
GET /api/posts      { "count": 1, …, "results": [ { "id": 1, "title": "Hi" } ] }
GET /api/posts/1    { "id": 1, "title": "Hi", "body": "Long text" }
```

- `list_serializer`, `retrieve_serializer`, `create_serializer` and
  `update_serializer` each take one action; `update` is PUT and PATCH.
  `serializer` covers the actions you did not name. An action the router serves
  with no serializer at all, while another has one, panics at startup.
- **An answer to a write uses the retrieve serializer**, so a client sees the same
  object after a save as after a `GET`.
- `?ordering=` and cursors use the list serializer: only what a list shows sorts it.
- A list loads only the relations its own serializer shows. With a `method` field
  it keeps every `select_related` join, as the method may read any of them.
- If one serializer puts `requires_perm` on a column, every other one that shows or
  writes that column needs it too. If not, the router panics at startup: a lock on
  one door is no use when the other door is open.
- `#[derive(ViewSet)]` has one serializer; for one per action, use the builder.

### Rendering for the caller

Rows render through `from_model_in` / `to_value_in` with a
`SerializerContext`: the signed-in user and the codenames they hold.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostOut {
    pub id: i64,
    #[serializer(source = "body", requires_perm = "posts.audit")]
    pub raw_body: String,                 // left out without the codename
    #[serializer(method = "is_mine", context)]
    pub mine: bool,
}

impl PostOut {
    fn is_mine(p: &Post, ctx: &SerializerContext) -> bool {
        ctx.user_id().is_some_and(|u| u.get() == p.author_id)
    }
}
```

Without the codename, a create, update or partial update that sends a
`requires_perm` field is a `403`. Codenames are read only when a serializer uses
the context.

Both `requires_perm` and `context` need the `tenancy` feature, like the codenames above: without it the caller is `None`, so a `requires_perm` field is always hidden and a write that sends it is always `403`, even for a superuser.

**Read the request.** A `context` method can also read the request it answers:

```rust
fn title(p: &Post, ctx: &SerializerContext) -> String {
    match ctx.header("accept-language") {
        Some("fr") => p.title_fr.clone(),
        _ => p.title.clone(),
    }
}
```

| Method | Gives |
|---|---|
| `ctx.header("accept-language")` | one header; always `None` for `Authorization`, `Proxy-Authorization` and `Cookie`, which hold secrets |
| `ctx.query("expand")` | one value from `?expand=…`, decoded (for `QUERY`, from its body) |
| `ctx.extension::<T>()` | a value your middleware put on the request |

The query is text a client wrote: check it before you trust it. Printing the
context with `{:?}` shows the user id and the superuser flag only. In your own
handler or a unit test, `SerializerContext::with_request(&parts)` adds the request.

### Input — requests are validated and filtered

On `create` and `update`, when a serializer is registered:

1. **Validation runs.** The serializer's `validate()` — every per-field
   `#[serializer(validate = "fn")]` plus the container-level cross-field
   `validate` — runs against the JSON body. On failure the request is rejected
   `422 Unprocessable Entity` (`validation_failed`) with the field-keyed error
   shape in `details`: a JSON object keyed by field name with arrays of
   messages, e.g. `{"title":["title must be at least 3 characters"]}`.
2. **Writable-field filtering.** Only the serializer's writable fields are
   persisted; `read_only` and `method`/computed fields a client posts are
   **ignored** (not written), and `source` renames are resolved to the model
   column. So a client can't set a server-controlled field by including it in
   the body.

> **Bodies are JSON only by default.** Any other `Content-Type`, or none, is a
> `415 unsupported_media_type`, so a cross-site HTML form cannot write. Call
> `accept_forms()` to read `application/x-www-form-urlencoded` too; with cookie
> or HTTP Basic auth, mount a CSRF layer as well. Form bodies skip `validate()`
> (there's no typed value to validate) but still get writable-field filtering.

#### Many-to-many links in the body: `many(writable)`

A service has many payment methods. With `#[serializer(many(writable))]` on the
field ([how to declare it](serializers.md#change-the-links-too-manywritable)), the
client sends the whole list it wants. The framework finds the difference and stores
only that:

```bash
curl -X PATCH localhost:8080/api/services/7 -H 'content-type: application/json' \
     -d '{"methods": [1, 4]}'
# {"id":7,"name":"Repair","methods":[1,4]}
```

| The body has | What happens to the links |
|---|---|
| `"methods": [1, 4]` | 1 and 4 are linked, others are unlinked |
| `"methods": []` | all are unlinked |
| no `methods` key (`PATCH` and `PUT`) | nothing changes |

The row and its links are saved together, or not at all. A link that stays keeps its
row in the link table.

- **A client can link only rows it may see.** Each new key passes the target's scopes,
  its `"view"` hook and `related_filter("methods", ..)`. A hidden row and a missing row
  give the same answer:

  ```text
  422 {"error":"validation_failed","message":"invalid input","status":422,
       "details":{"methods":["no such object: 99"]}}
  ```
- **Hidden links are safe.** If the row is linked to something the caller cannot see,
  the answer leaves it out and an update keeps it.
- The list must hold keys, at most 1,000; else a `422`. A key sent twice counts once.
- The number of queries does not grow with the number of keys.
- [Hooks](#run-your-own-code-when-a-row-is-saved-write_hooks) read the sent keys with
  `ctx.links("methods")`; `None` means the body did not send them.
- On an audited model the entry of the row holds
  `"methods": {"added": [4], "removed": [2]}`. The `m2m_changed` signal comes after the
  commit.
- The router panics at startup when the relation does not exist, when the target or the
  link table holds credentials or grants, or when the link table has a required column
  that a list of keys cannot fill. Give that column a default, or serve the link table
  with its own ViewSet.

Under the hood this is the `ModelSerializer` trait's `validate()`,
`writable_source_fields()` and `from_writable_json()` methods, all generated by
`#[derive(Serializer)]`. See the [serializers guide](serializers.md) for how to
write the validators.

---

## The two ways to define a ViewSet

Both produce an `axum::Router` of the same CRUD routes.

**1. The derive macro** — declarative, single-tenant; wire a serializer with
`serializer = …`:

```rust
#[derive(ViewSet)]
#[viewset(
    model         = Post,
    fields        = "id, title, body, status, author_id, published_at",
    serializer    = crate::blog::post_serializer::PostSerializer,
    filter_fields = "author_id, status",
    search_fields = "title, body",
    ordering      = "-published_at",
    page_size     = 20,
    allow_anonymous,
)]
pub struct PostViewSet;

let router = PostViewSet::router("/api/posts", pool);
```

**2. The builder** — `ViewSet::for_model(...)`, programmatic, tri-dialect
(PostgreSQL / SQLite / MySQL) and tenancy-aware; wire a serializer with
`.serializer::<S>()`:

```rust
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;

let router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .serializer::<PostSerializer>()
    .filter_fields(&["author_id", "status"])
    .search_fields(&["title", "body"])
    .ordering(&[("published_at", true)])    // true = DESC
    .page_size(20)
    .router("/api/posts", pool);       // tri-dialect Pool
```

Reach for the builder when you need SQLite/MySQL, multi-tenancy, a runtime-built
config, or the extras (throttling, cursor pagination, write hooks, actions, nested
routes, bulk delete, a serializer per action).

---

## The CRUD endpoints

Mounting at `/api/posts` wires all six REST operations:

| Verb | Path | Action | Success | Body |
|---|---|---|---|---|
| `GET` | `/api/posts` | **list** | 200 | paginated envelope (see [Pagination](#pagination)) |
| `POST` | `/api/posts` | **create** | 201 | the created object — *or an array, for bulk create* |
| `GET` | `/api/posts/{pk}` | **retrieve** | 200 | the object |
| `PUT` | `/api/posts/{pk}` | **update** (full) | 200 | the updated object |
| `PATCH` | `/api/posts/{pk}` | **partial update** | 200 | the updated object (only supplied fields change) |
| `DELETE` | `/api/posts/{pk}` | **destroy** | 204 | empty |

A trailing slash on the mount prefix is optional. These six verbs are wired,
plus an RFC 10008 `QUERY` collection action whenever the `admin` feature is on.
The routes are built with `axum::routing::get`, so axum answers `HEAD` from the
`GET` handler automatically; `OPTIONS` is not wired. **Bulk create** is free: `POST` a JSON
*array* and every element is inserted in order, inside one transaction. One bad
element rejects the whole batch and **leaves nothing behind** — whether it is
caught by validation or by the database.

> That second half was not true in older releases.
> Validation was atomic; the writes were one `INSERT` each with no transaction,
> so a unique or foreign-key violation on element 5 committed elements 0–4,
> returned `400 bulk entry 5`, and named none of the rows it had created.
> Constraint violations are exactly the class validation cannot decide up front.

A batch holds at most 1000 rows (`max_bulk_create(n)`; more is a `413`),
and each row spends one `create` throttle unit.

On a `#[rustango(soft_delete)]` model, `DELETE` stamps the column instead of
deleting, and every action treats a soft-deleted row as gone.

---

## Choosing which operations to expose

For a **read-only** resource (list + retrieve only), add `read_only`:

```rust
#[viewset(model = Post, fields = "id, title", read_only)]    // macro
ViewSet::for_model(Post::SCHEMA, &["id", "title"]).read_only() // builder
```

To leave out single write actions, call `.without(..)` on the builder. The
dropped verb is not mounted (it answers `405`) and is missing from the OpenAPI
document. `Update` covers both PUT and PATCH.

```rust
use rustango::api::viewset::WriteAction;

// everything except DELETE
ViewSet::for_model(Post::SCHEMA, &["id", "title"]).without(WriteAction::Destroy)
```

---

## `#[viewset(...)]` attribute reference

| Key | Example | Default | What it does |
|---|---|---|---|
| `model` | `model = Post` | **required** | The model the resource is built over. |
| `serializer` | `serializer = path::To::S` | none | Wire a serializer for typed **output + input** (see [above](#the-serializer-marriage-input--output)). |
| `fields` | `"id, title, body"` | **required** | The only fields responses render and bodies may write; other keys are ignored. A serializer narrows it. |
| `filter_fields` | `"author_id, status"` | none | Fields filterable via `?field=value` (+ lookups). |
| `filter_backend` | `filter_backend = OwnerOnly` | none | A `ViewSetFilter` (unit struct, call or closure) scoping every action, as `.filter_backend(..)`; repeat to stack. |
| `search_fields` | `"title, body"` | none | Fields the `?search=` box matches (case-insensitive OR). |
| `ordering` | `"-published_at, id"` | none | Default sort (`-` = DESC). |
| `page_size` | `20` | 20 | Rows per page (client `?page_size=` capped at 100). |
| `read_only` | *(flag)* | off | Expose GET (list + retrieve) only. |
| `allow_anonymous` | *(flag)* | off | Say that write actions with no codenames are meant to be open; without it (or `read_only`) they refuse to mount. |
| `accept_forms` | *(flag)* | off | Also read urlencoded write bodies; without it only JSON is read and anything else is a `415`. |
| `permissions(...)` | `permissions(create = "posts.add")` | none | Per-action permission codenames; needs `tenancy`. |

---

## Builder reference

`ViewSet::for_model(SCHEMA, &["id", "title"])` takes the field list: the only
fields responses render and bodies may write. Every other method returns `Self`:

| Method | Purpose |
|---|---|
| `serializer::<S>()` | Wire a serializer for typed output + input (tri-dialect). |
| `list_serializer::<S>()` / `retrieve_serializer` / `create_serializer` / `update_serializer` | Another serializer for that action ([example](#a-serializer-per-action)). |
| `select_related(&["author"])` | Join FK rows for `nested` / `slug` fields. |
| `prefetch_related(&["tags"])` / `prefetch_related_filtered("tags", qs)` | Load `many` fields, one query per relation. |
| `filter_fields(&["…"])` | Enable `?field=value` filtering. |
| `search_fields(&["…"])` | Enable `?search=`. |
| `ordering(&[("field", desc)])` | Default sort order. |
| `ordering_fields(&["…"])` | Whitelist which fields `?ordering=` may use. |
| `page_size(n)` | Default page size (≤ 100). |
| `max_page_size(n)` | Raise or lower the client cap itself (default 100). |
| `envelope(Envelope::new("data").field("status", "success"))` | Put every success body inside one outer object ([example](#keeping-the-json-shape-your-clients-know)). |
| `page_size_param("per_page")` | Rename the `?page_size=` query key. |
| `unpaged(max_rows)` | Send every row at once, at most `max_rows`; more is a `400` ([example](#a-short-list-without-pages)). |
| `max_offset(n)` | Deepest `?offset=` / `?page=` row; past it a 400 (default 10 000, `0` lifts it). |
| `count(false)` | Skip the `COUNT(*)`; `count` is then `null`. |
| `max_bulk_create(n)` | Most rows one bulk create may carry (default 1000). |
| `pk_param(name)` | Rename the path parameter used for detail routes (`pk_param_name()` reads it back). |
| `openapi_query(bool)` | Describe the `QUERY` route in the generated OpenAPI document (needs OpenAPI 3.2 tooling). Off by default; the route is mounted either way. |
| `related_filter(field, backend)` | Limit which target rows a body's FK or `many(writable)` keys may name; any other is a `422`. |
| `write_hooks(MyHooks)` / `hook_timeout(limit)` | Run your code around each write, in its transaction ([example](#run-your-own-code-when-a-row-is-saved-write_hooks)). |
| `lookup_field("slug")` | Name rows in the URL by this unique field ([example](#lookup_field-a-nice-url-instead-of-a-number)). |
| `upsert_on_put()` | `PUT` on a missing key creates the row ([example](#upsert_on_put-put-creates-a-row-that-is-not-there)). |
| `singleton()` | One row per caller at the prefix, picked by the filter backends ([example](#singleton-one-row-per-user-at-a-fixed-url)). |
| `detail_action(action, handler)` / `list_action(..)` | An extra route on one row or on the list ([example](#custom-actions-beyond-crud)). |
| `nested_under(Nested::new(Parent::SCHEMA, "fk"))` | Serve rows under one parent row ([example](#nested_under-rows-under-a-parent-row)). |
| `bulk_destroy(max)` | `DELETE` on the collection deletes many rows, all or nothing ([example](#bulk_destroy-delete-many-rows-at-once)). |
| `read_only()` | GET-only. |
| `allow_anonymous()` | Writes without codenames are intended; without it they refuse to mount. |
| `accept_forms()` | Also read urlencoded write bodies (default: JSON only, else `415`). |
| `strict_bodies(true)` | A write body (JSON or form) with an unknown or read-only top-level key is a `400` naming each key (default: ignored). Keys inside a JSON field are not checked. |
| `permissions(ViewSetPerms::default().with_list(…))` / `permissions_for_model::<T>()` | Per-action codename gates; both need `tenancy`. |
| `cursor_pagination("id")` / `cursor_pagination_desc("id")` | Keyset pagination (skips `COUNT(*)`). Any totally-ordered NOT NULL column: integer, timestamp, date, uuid or string. |
| `limit_offset_pagination()` | `?limit=&offset=` windowing. |
| `pagination(PaginationStyle::…)` | Set the style explicitly. |
| `filter_backend(closure)` | Add custom `WHERE` predicates beyond `filter_fields`. |
| `throttle(…)` / `throttle_all(max, secs)` | Per-action rate limits, per signed-in user, else per IP (`ViewSetThrottle::with_key`); `QUERY` spends the list budget. |
| `skip_object_permissions()` | Skip the app's object-permission hooks and queryset scopes, for an API that guards its rows itself. The framework's own hooks still run. |
| `view_hook_scan_cap(n)` | Most rows a list reads to run the `"view"` hook (default 2 000, the admin's is 10 000; at most 100 000); past it a page or offset list is a `400` (cursor lists keep working). A serializer `nested` / `many` / `slug` field onto a table with a `view` hook panics at mount, unless `skip_object_permissions()`; queryset scopes apply to the related rows. |
| `router(prefix, pool)` | Mount tri-dialect (PG / SQLite / MySQL). |
| `tenant_router(prefix)` | *(tenancy)* mount with per-request tenant resolution. |

With `strict_bodies(true)`, a `POST {"title": "Hi", "titel": "x", "id": 9}`
(`id` is read-only) answers:

```text
400 {"error":"bad_request","message":"invalid input","status":400,
     "details":{"titel":["unknown or read-only field"],"id":["unknown or read-only field"]}}
```

Every offending key gets the same message, so a refusal does not say which
columns exist. A key a codename locks still answers `403`. It works the same
on every backend and in both tenant modes.

---

## Filtering, search and ordering

All driven by query params on the **list** endpoint.

**Filtering** — each `filter_fields` entry accepts `?field=value` (exact) plus
richer lookups via a `__suffix`:

```
?status=published
?author_id__in=1,2,3
?published_at__gte=2026-01-01
?title__icontains=rust
?body__isnull=false
```

Supported lookups: `iexact`, `ne`, `gt`, `gte`, `lt`, `lte`, `in`, `not_in`,
`range` (`lo,hi`), `contains`, `icontains`, `startswith`, `istartswith`,
`endswith`, `iendswith`, `isnull`, and the date parts `year`, `month`, `day`,
`hour`, `minute`, `second`, `quarter`, `week`, `week_day`, `date`, optionally
followed by a comparison (`created_at__date__gte=2026-01-01`). No suffix = exact.
A plain date on a datetime `__gte` / `__lte` covers that whole UTC day.

An empty value is no filter. An unknown lookup or a value that does not parse
is a `400` naming the param; with a `filter_backend` registered, an unknown
lookup is left to the backend. The LIKE lookups need a string field. Fields not
in `filter_fields` are ignored.

**JSON key paths** — `filter_fields(&["data"])` opens no key inside `data`.
List each path with the JSON type its value is parsed to:

```rust
.filter_json_paths(&[("data__status", JsonAs::String), ("data__count", JsonAs::Number)])
```

`?data__status=open`, `?data__count__gt=5` and `?data__count__in=1,2` then
filter as the ORM's [key-path lookups](orm.md#key-path-lookups) do. Only the
listed path plus one lookup matches; a deeper key is not a filter. A value
that does not parse to the declared type is a `400`.

**Search** — `?search=term` matches `search_fields` with a case-insensitive OR.

**Ordering** — `?ordering=field,-other` (`-` = DESC). Any field the response
shows (with a serializer, the fields it renders) is sortable unless you set
`.ordering_fields([...])` to restrict it. Without a param, the
`ordering` default applies, else the model's `default_order`; the primary
key always breaks ties. They all compose.

---

## Pagination

> **Pitfall — paginate on a deterministic order.** Page-number and
> limit/offset pagination assume a stable sort; ordering on a non-unique column
> (or none) lets rows shift between pages — duplicated or skipped. Always add a
> unique tiebreaker, e.g. `ordering = "-published_at, id"`. (Both also run
> `COUNT(*)` for every page but the last; cursor pagination skips it for large
> tables.)

Three styles; page-number is the default. The list envelope differs per style:

**Page-number** (default) — `?page=2&page_size=20`:

```json
{ "count": 137, "page": 2, "page_size": 20, "last_page": 7, "results": [ … ] }
```

**Cursor** — `.cursor_pagination("id")` (or `_desc`); skips `COUNT(*)`, ideal
for very large tables. The field must be **totally ordered**: an integer,
timestamp, date, uuid or string. `"id"` is the usual choice; a `created_at`
timestamp is the other, and is what you want on an append-only table. A float,
bool, json or blob column panics at build time rather than failing per request.
`?cursor=<token>&page_size=20`:

```json
{ "page_size": 20, "next": "<opaque-cursor-or-null>", "results": [ … ] }
```

**Limit/offset** — `.limit_offset_pagination()`. `?limit=20&offset=40`:

```json
{ "count": 137, "limit": 20, "offset": 40, "results": [ … ] }
```

`page_size` / `limit` are clamped to `max_page_size` (default 100).

### Keeping the JSON shape your clients know

Clients of an older API may expect every answer inside the same outer object, an
**envelope**: the letter is your data, the envelope is what it travels in. They
may also use another name for the page size. Both are one line:

```rust
use rustango::api::viewset::{Envelope, ViewSet};

ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    .envelope(Envelope::new("data").field("status", "success"))
    .page_size_param("per_page")
    .read_only()
    .router("/api/posts", pool.clone())
```

```text
GET /api/posts/1
{ "data": { "id": 1, "title": "Hi" }, "status": "success" }

GET /api/posts?page=2&per_page=10
{ "data": { "count": 137, "page": 2, "page_size": 10, "last_page": 14, "results": [ … ] }, "status": "success" }
```

- The envelope goes around every success: list, detail, create (one or many),
  update and `QUERY`. An error is never in it (change errors with
  [`ErrorFormat`](api-conventions.md)), and a delete still answers an empty `204`.
- `field(name, value)` adds a fixed value, so the [OpenAPI](openapi.md) document
  can describe the same object.
- `page_size_param` renames the query key only. The old `?page_size=` then does
  nothing, and the `page_size` key in the answer keeps its name. `max_page_size`
  still caps it. `"limit"` works too.
- A name that already means something else (`page`, `cursor`, `offset`,
  `ordering`, `search`, or one of your filters) panics at startup.

Building next and previous links by hand? Give them the same name:

```rust
use rustango::api::pagination::page_number_links;

let links = page_number_links("/api/posts", 2, 10, 137).page_size_param("per_page");
// links.next == Some("/api/posts?page=3&per_page=10")
```

### A short list without pages

Some tables are short and stay short: countries, currencies, settings. A client
wants them all at once. `unpaged(max_rows)` sends every row:

```rust
ViewSet::for_model(Country::SCHEMA, &["id", "name"])
    .read_only()
    .unpaged(300)
    .router("/api/countries", pool.clone())
```

```text
GET /api/countries
{ "count": 249, "results": [ … ] }
```

- `max_rows` is a safety limit, from 1 to 10 000. If more rows match, the answer is
  a `400` that says so. You never get a list with rows missing and no warning.
- Filters, `?search=` and `?ordering=` work; `?page=` and `?page_size=` do nothing.
- `count` is the number of rows sent, so there is no extra `COUNT(*)` query.
- With cursor or limit/offset pagination it panics at startup: choose one.

### Paging by hand

A hand-written endpoint or an HTML list can use the same helpers the ViewSet uses. `Paginator` knows only numbers, never rows: you give it the row count and the page size, then run the query yourself with the `limit` and `offset` it works out. A page number that is too small or too big is clamped, so a bad `?page=` never errors.

```rust
use rustango::api::pagination::{LinkHeaderBuilder, PageInfo, Paginator};

let paginator = Paginator::new(137, 20);             // 137 rows, 20 per page: 7 pages
let page = paginator.get_page(2);
let (limit, offset) = (page.limit(), page.offset()); // 20 and 20

// A `Link` header with first, prev, next and last, ready for an API response.
let link = LinkHeaderBuilder::new("/api/posts")
    .with_page_info(PageInfo::new(2, 7))
    .build();
```

For an HTML pager, `paginator.get_elided_page_range(page.number, 3, 2)` gives the marks for `1 2 … 11 12 13 … 49 50`. For a very large table, `CursorPaginator` pages by a key instead of an offset; you write the `WHERE` yourself.

---

## Validation

With a **serializer wired**, the create/update path runs the serializer's
validators and returns field-keyed `422`s — the recommended way to validate (see
[the marriage](#the-serializer-marriage-input--output) and the
[serializers guide](serializers.md#validation)). Three layers run:

- **Declarative constraints** — `max_length` / `min_length` / `min` / `max`, and
  by default the field **inherits the model's** `max_length` / `min` / `max` /
  `choices`. So a `#[rustango(max_length = 200)]` column is length-checked on the
  API with no extra config, turning would-be DB-constraint `500`s into friendly
  `422`s with `details` like
  `{"title":["Ensure this value has at most 200 characters."]}`.
- **Per-field** `validate = "fn"` and a **cross-field** `validate` hook — your
  custom rules (formats, cross-field, business logic).

Independently of a serializer, the write path always enforces the **schema**:

- **Types are coerced and checked** — a bad `i64` / `DateTime` / `Uuid` / `bool`
  value is a `400` naming the field.
- **JSON types must fit the field** — a JSON number, bool, array or object is
  never read as text: `true` or `5` on a string field, or `1` on a bool, is a
  `400`. Arrays and objects fit only JSON, array, range, hstore, vector and
  geometry fields. JSON strings read as before (`"5"` fills an integer field).
  A text array takes only strings, so `["a", null]` is a `400`.
- **Required / NOT NULL** — a missing non-nullable field (or empty string for a
  non-nullable `String`) is a `400`; nullable fields accept empty → `NULL`.
  In a JSON body only `null` is `NULL`: `""` on a nullable `String` stays `""`.
- **Numbers** — NaN and infinity are a `400`; a decimal sent as a JSON number
  keeps all its digits.
- **Database constraints** — a duplicate key is a `409` (`conflict`); foreign
  keys and check constraints surface as a `400` on INSERT/UPDATE.

So even without a serializer you get type + required + DB-constraint validation;
wire a serializer to get declarative length/range/choice checks (auto-inherited)
plus your own per-field and cross-field rules.

### Error response shapes

Every ViewSet error is an [`ApiError`](api-conventions.md) body, the same shape
your own handlers send:

```json
{"error": "<machine code>", "message": "<sentence>", "status": 400}
```

- `error` is a stable code, see [all codes](api-conventions.md#error-codes).
  Branch on it.
- Serializer validation is a `422` `validation_failed`, with the field map in
  `details`:
  `{"title": ["Ensure this value has at most 200 characters."], "non_field_errors": [ … ]}`.
  The type-coercion and required `400`s above are `bad_request` with the reason
  in `message`; a database-constraint `400` withholds the driver text.
- A write that lost a conflict is a `503` with `Retry-After`. Send it again.
- A `5xx` never carries the cause unless `RUSTANGO_DISCLOSE_ERRORS` is set. It
  is logged; `message` is generic.

**Another shape for errors.** Old clients may expect their own error body. Give
the router an error format, a small function that writes the body:

```rust
use axum::response::{IntoResponse, Response};
use rustango::http::api_errors::ApiError;
use rustango::http::error_format::{ErrorContext, ErrorFormat, ErrorFormatRouterExt, ErrorRenderer};

struct OldShape;

impl ErrorRenderer for OldShape {
    fn render(&self, err: &ApiError, _: &ErrorContext<'_>) -> Response {
        axum::Json(serde_json::json!({
            "ok": false, "reason": err.message(), "fields": err.details(),
        }))
        .into_response()
    }
}

let app = posts.router("/api/posts", pool.clone()).error_format(ErrorFormat::custom(OldShape));
```

```text
POST /api/posts {"title": "ab"}
422 { "ok": false, "reason": "invalid input", "fields": { "title": ["…"] } }
```

It writes every refusal: a bad body, a missing permission, a `404`. The status and
headers such as `Retry-After` stay. See [error formats](api-conventions.md).

---

## Permissions and throttling

> **Reads are public by default; writes are not.** A ViewSet with no codenames
> serves list and retrieve to anyone, and refuses to mount while create, update
> or destroy has none, unless it is `read_only` or `allow_anonymous`.

**Permissions** gate each action on codenames. A user needs all of an action's codenames:

```rust
use rustango::api::viewset::{ViewSet, ViewSetPerms};

ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .permissions(ViewSetPerms::default()
        .with_list(vec!["posts.view".into()])
        .with_retrieve(vec!["posts.view".into()])
        .with_create(vec!["posts.add".into()])
        .with_update(vec!["posts.change".into()])
        .with_destroy(vec!["posts.delete".into()]))
    .tenant_router("/api/posts");
```

Each action also takes an any-of list, `with_list_any(…)` … `with_destroy_any(…)`:
the user then needs one of those codenames as well, say `posts.view` or
`posts.change`. A request reads the user's codenames once, however many
checks it runs.

The same rules guard a plain route: `.require_perm("posts.view")`,
`.require_any_perm(&["posts.view", "posts.change"])` or
`.require_all_perm(&[…])`, inside `require_auth`. A handler or custom action
reads the caller's codenames with the `CallerPerms` extractor, which reuses
the request's read:

```rust
use rustango::auth::permissions::CallerPerms;

async fn export(perms: CallerPerms) -> StatusCode {
    if !perms.has_any(&["posts.view", "posts.export"]) {
        return StatusCode::FORBIDDEN;
    }
    StatusCode::OK
}
```

`require_perm` takes the same rules as the decorators: a codename, a `String`,
an array (all of them) or a `PermRule`. `CallerPerms` reads the auth layer's
user, else the tenant session's, so it also works behind the decorator gates.

On `tenant_router` the user must belong to the routed tenant. On a fixed-pool
`.router(prefix, pool)` only a user your own single-database auth layer put on
the request counts; a tenant's user (`require_auth`, a session) is refused with
`403`. Under tenancy, mount gated ViewSets with `tenant_router`.

An empty action list = no check. Enforcement reads an authenticated user from
the request (the `tenancy` auth integration); superusers bypass, a missing user
is denied. `.permissions_for_model::<Post>()` auto-fills the standard
`<table>.view` / `.add` / `.change` / `.delete` codenames (`posts.view`, … for
the `posts` table). Codenames need the `tenancy` feature: without it a ViewSet
that sets any refuses to mount, with a panic naming the fix. On a
single-database app, put your own auth layer in front and use `allow_anonymous`,
or `read_only`. [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication) shows such a
layer in full: reads public, writes need a Bearer token.

**Object permissions.** A ViewSet runs the same hooks as the admin
(`register_object_permission!`, `register_queryset_scope!`):

- `add` on create, on the request and on each written row; a bulk create is all
  or nothing, and a refusal is a `403` with `{"details": {"index": i}}`;
- `view` on retrieve, update and delete: a hidden row is a `404`, so its id
  is not confirmed; then `change` on update and `delete` on delete (soft
  delete too), a `403`. Hooks see every scalar field of the stored row,
  read locked in the write's transaction, so a concurrent edit cannot slip
  between the check and the write;
- `view` on lists: hidden rows are left out of the page and the count. Past
  `view_hook_scan_cap` rows a page or offset list is a `400`, since a window
  counted over hidden rows would reveal them; narrow it with filters, add a
  queryset scope (which scales) or use cursor pagination;
- queryset scopes narrow every read and write, and a create or update whose
  row would land outside them is a `403` that writes nothing; an FK may not
  name a target row its scopes or `view` hook hide (`422`); a create or
  update the `view` hook would hide is a `403` that writes nothing.

`change` checks the stored row only: a queryset scope, or a pinned column
(`OwnedBy`, `WritePin`), is what stops a row moving to another owner. On a
tenant route, a credential bound to another tenant than the routed one, or to
no tenant, is a `403`: its user id is not this tenant's.
`auth::object_permissions::Actor::of(&parts)` tells a hook who is asking: a
tenant user (`TenantUser`: a tenant admin session or a user token), a
bare-admin session (`AdminUser`, its id a `rustango_admin_users` row), an
operator, an agent, or nobody. A hook that matches on `Actor` needs an
`AdminUser` arm. `auth::object_permissions::is_superuser`
is the superuser rule, and an agent token is never a superuser.
`rustango_api_keys`, `rustango_agents`, `rustango_agent_grants`, the agent skill
tables, `rustango_operators`,
`rustango_admin_users`, the grant tables (`rustango_permissions`, `rustango_roles`,
`rustango_role_permissions`, `rustango_user_roles`, `rustango_user_permissions`)
and the SSO tables are refused by
`ViewSet::for_model` and by the five template views.

**Throttling** limits how many requests one caller may send in a time window, per action:

```rust
ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .throttle_all(60, 60)              // 60 requests / 60s per caller, every action
    .router("/api/posts", pool);
```

Or give each action its own rule; one you leave out has no limit:

```rust
use rustango::api::viewset::{ThrottleRule, ViewSetThrottle};

.throttle(ViewSetThrottle::default()
    .with_create(Some(ThrottleRule::new(10, 60)))
    .with_actions(Some(ThrottleRule::new(30, 60)))) // your own actions, each its own count
```

Over the limit, the answer is `429 Too Many Requests` with `Retry-After`.

**Who is one caller?** A signed-in user counts as that user, from any address. Think
of a library card: it is yours in every branch. Everybody else counts by IP address
(`TrustedRealIp`, else the socket; see [security.md](security.md)).

- Only a login that an auth layer has checked counts as a user. Wrong tokens count by
  IP, so sending a new bad token each time does not help. Put the auth layer around
  the ViewSet, as you do for permissions.
- Each tenant counts on its own. User 7 of `acme` and user 7 of `other` are two people.
- An agent token counts as the user who owns it.
- Your build decides which logins are known. With the `tenancy` feature, all logins of the
  framework count as users. Without it, only a `SessionLayer` login does (feature
  `sessions`, see [sessions](auth-sessions.md)). Any other login, such as your own token
  check, then counts by IP.
- Can anyone sign up? Then one person can make many accounts. Limit the sign-up route
  too, or count by IP only:

```rust
use rustango::api::viewset::{ThrottleKey, ViewSetThrottle};

.throttle(ViewSetThrottle::all(60, 60).with_key(ThrottleKey::Ip))
```

**Several servers.** The counts live in the app's shared cache, so all servers share one
limit: `[cache] backend = "redis"`, or any shared cache you give to
`cache::configure_shared`, such as the database cache ([caching](caching.md)). Each
request with a limit then costs one more cache call. Without a shared cache, or while it
is down, each process counts alone, and boot logs a warning. A bulk create or a bulk delete
spends one unit per row there too, all or none.

- You need no extra feature for this. Only Redis needs one: `cache-redis`.
- Do you use the database cache and [`atomic_requests`](transactions.md)? Give the cache
  **its own pool**. A count must stay even when the request fails and its transaction is
  undone, so the cache refuses to count inside that transaction. Each process then counts
  writes alone, and the log says so once.

**One limit per place.** Each mount has its own limit, by its full path. `/v1/posts` and
`/v2/posts` count apart, also when you nest the same router twice.

---

## Run your own code when a row is saved: `write_hooks`

A **hook** is a function of yours that the framework calls at a fixed moment. Think of
a parcel: you may look inside before the box is closed, and stick a label on after.
Write the moments you need; the others do nothing.

```rust
use rustango::api::viewset::{HookError, ViewSet, WriteCtx, WriteHooks};
use rustango::core::Column as _;
use rustango::http::api_errors::ApiError;

struct PostHooks { mailer: Mailer }

impl WriteHooks for PostHooks {
    type Model = Post;

    async fn before_save(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        if ctx.old().is_some_and(|post| post.locked) {
            return Err(ApiError::conflict("this post is locked").into());
        }
        if let Some(title) = ctx.get(Post::title)? {
            ctx.set(Post::slug, slugify(&title))?;
        }
        Ok(())
    }

    async fn after_save(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        Event { id: Auto::Unset, name: "saved".into() }.insert_tx(ctx.tx()).await?;
        let mailer = self.mailer.clone();
        ctx.after_commit(async move { mailer.send_news().await });
        Ok(())
    }
}

ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    .write_hooks(PostHooks { mailer })
    .tenant_router("/api/posts");
```

```text
PATCH /api/posts/1 {"title": "New"}
409 { "error": "conflict", "message": "this post is locked", "status": 409 }
```

| Method | When |
|---|---|
| `before_save` | the body passed every check, nothing is written yet |
| `after_save` | the row is written, not yet committed |
| `before_delete` / `after_delete` | around a delete or a soft delete |
| `missing_on_bulk_delete` | a [bulk delete](#bulk_destroy-delete-many-rows-at-once) names rows the caller cannot reach |

Everything happens in one **transaction**: all of it is saved, or none of it. If a hook
returns an error, the row goes back to what it was.

| On `ctx` | Gives |
|---|---|
| `old()` | the stored row before this write, locked; `None` on a create |
| `get(Post::title)?` | the value this write stores; `None` when it leaves the column alone |
| `set(Post::slug, "hi")?` | stores another value, also in a column the API hides; `before_save` only |
| `tx()` | the transaction, for your own queries |
| `links("methods")` | the keys sent for a [`many(writable)`](#many-to-many-links-in-the-body-manywritable) relation; `None` when not sent |
| `key()` | the primary key; `None` on a create until the row is written |
| `parts()`, `user_id()`, `is_superuser()` | the request and the signed-in user |
| `after_commit(work)` | work for once the row is really saved, such as a mail |

Good to know:

- **What you set is checked again**: the field's rules, and whether the caller may link
  that foreign key. Before the commit the row must still be one the caller may reach,
  else the answer is a `403`.
- `set` refuses a column that a filter backend sets, that holds a credential, that only
  a superuser may change, the soft-delete column, a generated column and the key of a
  stored row. That is a mistake in the hook, so it is a logged `500`.
- An `ApiError` is sent as it is. A failed query is a `500`. If the database stops two
  writes that wait for each other (a **deadlock**), the whole write runs once more, hooks
  included; another lost conflict is a `503`.
- A hook runs also when a `PATCH` changes nothing. A bulk create runs every
  `before_save`, then writes the rows, then runs every `after_save`.
- `after_commit` work is dropped when the write fails. The answer waits for it, and an
  error in it is only logged. Inside an open `atomic` block it waits for that block.
- **Use `ctx.tx()`, not a pool**, and make no slow network call in a hook: other requests
  wait for the row you hold. All hooks of one write have 10 seconds together, then the
  answer is a `503`. Change it with `.hook_timeout(Duration::from_secs(3))`.
- Model signals (`post_save` and the others) do not fire for ViewSet writes; use a hook.
- With hooks of another model, the router panics at startup.
- `#[derive(ViewSet)]` has no hooks; use the builder.

---

## Find a row by another field, create by PUT, one row per user

### `lookup_field`: a nice URL instead of a number

By default the URL names a row by its primary key: `/api/pages/42`. A **lookup field**
is another column that names the row, such as a slug (a short, URL-friendly name):

```rust
ViewSet::for_model(Page::SCHEMA, &["id", "slug", "title"])
    .lookup_field("slug")
    .tenant_router("/api/pages");
```

```text
GET /api/pages/hello-world      200 {"id": 42, "slug": "hello-world", "title": "Hello"}
GET /api/pages/Hello-World      404
POST /api/pages {"slug": "news", "title": "News"}
201  Location: /api/pages/news
```

- The field must be unique, not null, an integer, text or a UUID, and in the fields
  the answers show. Otherwise the router panics at startup and says why.
- The match is exact on every database: `Hello` does not find `hello`. (MySQL
  usually ignores case; here it does not.) On MySQL, two slugs that differ only in
  case still clash when you save them, as a `409`.
- A `PUT` whose body names another slug than the URL is a `400`, and nothing is saved.
  To rename a row, send the new slug with `PATCH`.
- After the lookup, the request goes on with the primary key, so every other rule
  works as before.

### `upsert_on_put`: PUT creates a row that is not there

An **upsert** is "update, or insert if missing". With `upsert_on_put()`, a `PUT` on a
key that has no row creates it, at that key:

```rust
ViewSet::for_model(Page::SCHEMA, &["id", "slug", "title"])
    .lookup_field("slug")
    .upsert_on_put()
    .tenant_router("/api/pages");
```

```text
PUT /api/pages/about {"title": "About us"}     201  Location: /api/pages/about
PUT /api/pages/about {"title": "About"}        200  (the row exists now: replaced)
```

- To create, the caller needs the **create** codename; to replace, the **update** one.
  A caller with only one of them gets a `404` or a `403` for the other case.
- The create follows the create's rules: its writable fields, its filter-backend pins,
  its `add` hooks and its throttle.
- If the body names another key than the URL, the answer is a `400`, whether the row
  exists or not. A JSON body may
  leave the key out: it comes from the URL. This works with `strict_bodies(true)` too.
- The key must be one the client picks: a lookup field, or a primary key the database
  does not number. With an auto-numbered key the router panics at startup.
- Two `PUT`s for the same new key at the same time: one creates the row, the other
  replaces it. Inside your own open `atomic` block, the second may get a `409` or `503`.
- A caller who may create can learn that a key is taken, even by a row it cannot see:
  it gets a `404` there instead of a new row. Every unique field tells this much.

### `singleton`: one row per user, at a fixed URL

Some data has one row per user, such as settings. A **singleton** route serves that
row at the prefix itself, with no key in the URL. Your filter backend picks the row:

```rust
ViewSet::for_model(Settings::SCHEMA, &["theme", "language"])
    .filter_backend(OwnedBy::new("user_id"))
    .singleton()
    .upsert_on_put()
    .tenant_router("/api/me/settings");
```

```text
GET   /api/me/settings                      404   (nothing saved yet)
PUT   /api/me/settings {"theme": "dark"}    201
PATCH /api/me/settings {"language": "fr"}  200
GET   /api/me/settings                      200 {"theme": "dark", "language": "fr"}
```

- It mounts `GET`, `PUT` and `PATCH` only: no list, no `POST`, no `DELETE`.
- It needs at least one filter backend, else the router panics at startup.
- With `upsert_on_put()`, a `PUT` creates the row. A filter backend must then pin a
  **unique** field (here `user_id`), so two first requests cannot make two rows. Without
  such a pin the create is a logged `500`.
- If the scope still finds two rows, the answer is a logged `500`: fix the backend.

`#[derive(ViewSet)]` has none of these three; use the builder. They work the same on
PostgreSQL, MySQL and SQLite, with `router` and `tenant_router`.

---

## Custom actions beyond CRUD

An **action** is one more route on a ViewSet, next to the five. Think of a
"publish" button: it is not a create or an update, but it works on one row.
Your handler runs only after the framework did every check the five routes do.

### `detail_action`: work on one row

```rust
use axum::http::Method;
use rustango::api::viewset::{DetailCtx, HookError, RouteAction, ViewSet};

ViewSet::for_model(Post::SCHEMA, &["id", "title", "published"])
    .permissions_for_model::<Post>()
    .detail_action(
        RouteAction::new("publish", Method::POST).perms(["post.publish"]),
        |mut ctx: DetailCtx<Post>| async move {
            ctx.in_tx(|row, tx| Box::pin(async move {
                row.published = true;
                row.save_on(&mut *tx).await?;
                Ok(())
            }))
            .await?;
            Ok::<_, HookError>(axum::Json(serde_json::json!({"published": true})))
        },
    )
    .tenant_router("/api/posts");
```

```text
POST /api/posts/42/publish      200 {"published": true}
POST /api/posts/99/publish      404   (no such row, or you cannot see it)
```

What happens before your handler runs:

- The codenames are checked. A write action (not `GET`) with no `.perms(..)` does
  not mount, unless the ViewSet has `allow_anonymous()`. A `GET` action needs the
  retrieve codename too, unless you call `.public()`.
- The row is found by its key, inside the queryset scopes and filter backends.
- The object-permission hooks judge it: `view`, and for any method but `GET` also
  `change`. `.object_action("publish")` asks the `publish` hook instead of `change`.
- A hidden or missing row is a `404`; a row the hook refuses is a `403`.

`DetailCtx` gives you `row()`, `key()`, `parts()`, `json::<T>()` for the body,
`user_id()`, `is_superuser()` and `unscoped_pool()`. That last one is the plain
database: no scope or hook applies there, and its name says so. `query_params()` reads
the `?key=value` part, and `into_row()` gives you the row to keep.

`ctx.in_tx(..)` opens a transaction, locks the row, checks it again (it may have
changed since), and runs your code. `Ok` commits; an error rolls back. Return a
`HookError`: `?` works on both `ApiError` and database errors.

The options of a `RouteAction`:

| Option | Default | What it does |
|---|---|---|
| `new(name, method)` | needed | the last part of the URL, and `GET`, `POST`, `PUT`, `PATCH` or `DELETE` |
| `.perms([..])` | none | the caller needs **all** of these codenames |
| `.perms_any([..])` | none | the caller needs **one** of these codenames |
| `.public()` | off | a `GET` action that does not also need the list or retrieve codename; another method panics at startup |
| `.object_action("publish")` | `change`; nothing for `GET` | the object-permission hook that judges the row; only on a `detail_action`. Your own hook name must be registered, else the router panics at startup; `view`, `add`, `change` and `delete` may have no hook |
| `.throttle(ThrottleRule::new(5, 60))` | the ViewSet's `actions` rule | its own limit, here 5 calls in 60 seconds |
| `.request::<T>()`, `.response::<T>()` | not described | the body shapes in the [OpenAPI document](openapi.md#your-own-actions-in-the-document); needs the `openapi` feature |

### `list_action`: work on the list

```rust
ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    .permissions_for_model::<Post>()
    .list_action(
        RouteAction::new("count", Method::GET),
        |ctx: ListCtx<Post>| async move {
            let n = ctx.queryset().count(ctx.unscoped_pool()).await?;
            Ok::<_, HookError>(axum::Json(n))
        },
    )
    .tenant_router("/api/posts");
```

`ctx.queryset()` reaches only the rows the caller may list: scopes, filter
backends, and the `view` hook up to `view_hook_scan_cap`.

Good to know:

- An action has the URL `<prefix>/<name>` (list) or `<prefix>/{pk}/<name>` (row).
  A name is lowercase letters, digits, `_` and `-`. The names of the built-in routes
  (`list`, `create`, `destroy`, ...) are taken. The same name may serve several methods;
  each method then has its own codenames and its own throttle count.
- A list action wins over a row with the same key in the URL. With `lookup_field("slug")`
  and a list action `count`, `/api/posts/count` is the action, for every method. A post
  whose slug is `count` is hidden behind it. Pick an action name that no slug uses.
- `ctx.json::<T>()` answers a `400` when the body does not fit `T`.
- With more rows than `view_hook_scan_cap`, a list action answers a `400`, as a list does.
- A wrong setup (another model's handler, a taken name, a list action on a
  singleton, a hook name nobody registered) stops the router at startup with the fix
  in the message.

### `nested_under`: rows under a parent row

Comments belong to a post. **Nested** routes put that in the URL:
`/api/posts/7/comments`. The `{post_id}` part names the parent.

```rust
use rustango::api::viewset::Nested;

ViewSet::for_model(Comment::SCHEMA, &["id", "post", "body"])
    .permissions_for_model::<Comment>()
    .nested_under(Nested::new(Post::SCHEMA, "post").parent_filter(OwnedBy::new("author_id")))
    .tenant_router("/api/posts/{post_id}/comments");
```

```text
GET  /api/posts/7/comments              200  (only post 7's comments)
GET  /api/posts/8/comments              404  (not your post: no comment is read)
POST /api/posts/7/comments {"body": "Hi", "post": 8}   201  (saved under post 7)
```

- Every route checks the parent first, with one query: a missing or hidden post is
  a `404`, and no comment query runs. This covers actions and bulk delete too.
- The parent's own filters (like `OwnedBy`) live on its ViewSet, not on the model.
  So say who sees a parent: `.parent_filter(..)`, or `.parent_unfiltered()` when its
  scopes and hooks are enough. With neither, the router panics at startup.
- A child ViewSet with codenames also needs the parent's `view` codename
  (`post.view`). Change that with `.parent_perms([..])`.
- A key that cannot be read, such as `/api/posts/abc/comments`, is a `400`.
- The foreign key (`post`) is pinned: a body cannot move a comment to another post.
- One level only. The prefix has exactly one `{..}` part.

### `bulk_destroy`: delete many rows at once

```rust
ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    .permissions_for_model::<Post>()
    .bulk_destroy(100)
    .tenant_router("/api/posts");
```

```text
DELETE /api/posts?id__in=1,2,3      204
DELETE /api/posts  [1, 2, 3]        204   (keys in a JSON body, for long lists)
DELETE /api/posts?id__in=1,999      404   (999 is missing: nothing is deleted)
```

- **All or nothing.** All rows are locked and judged first, then deleted in one
  transaction. A missing or hidden key is a `404` and nothing is deleted.
- A row you can see but may not delete (its `delete` hook says no) is a `403`, and
  nothing is deleted.
- To delete the rows that exist and skip the rest, say so in a
  [hook](#run-your-own-code-when-a-row-is-saved-write_hooks). The default is
  `OnMissing::Stop`, the `404` above:

  ```rust
  impl WriteHooks for PostHooks {
      type Model = Post;

      async fn missing_on_bulk_delete(
          &self,
          _ctx: &mut WriteCtx<'_, Post>,
          _keys: &[SqlValue],
      ) -> Result<OnMissing, HookError> {
          Ok(OnMissing::Skip)
      }
  }
  ```

  ```text
  DELETE /api/posts?id__in=1,999      200 {"deleted": [1], "missing": [999]}
  ```
- At most `max` keys (and never over 1 000); duplicates count once. Any other query
  parameter, or an empty list, is a `400`. With a `lookup_field`, the keys are its
  values: `?slug__in=a,b`. They match as in the URL: exactly, or in any case when the
  field is `citext`.
- You may name a parent and its child together. If the database deletes the child along
  with the parent (`on_delete = "cascade"`), both count as deleted.
- Each row spends one unit of the `destroy` throttle. More keys than the throttle
  allows in one window is a `413`.
- A row that other rows still point at is a `409`, and nothing is deleted.
- The router panics at startup when `max` is 0 or over 1 000, or when the ViewSet has no
  delete route (`read_only()`, `without(Destroy)` or `singleton()`).
- It runs the same number of queries for 2 keys or 100, unless you have per-row
  `before_delete` / `after_delete` hooks.

For extra `WHERE` logic, `.filter_backend(…)` contributes predicates without a
separate route. All of this is builder-only; `#[viewset(...)]` users switch to the
builder for it. It works the same on PostgreSQL, MySQL and SQLite, with `router`
and `tenant_router`.

### Scoping rows to the authenticated principal

A backend runs on **every** action — `list`, `retrieve`, `update`, `destroy` —
so it narrows the rows the whole resource can reach. A row the backend excludes
is a **404** on the item routes, not a 403: a 403 would confirm the id exists.

Identity must come from the credential, never from the query string. A
`?owner_id=` filter is not a scope — it is a parameter the caller chooses.

A scope narrows reads only. A backend that owns a column also implements
`write_pins`, so create stores the owner and update cannot change it; returning
`WritePin::Deny` refuses the write with a 403.

A model's static global scopes also limit what is read, not what is written: a
create or update may leave the scope (201 with only the key, or 204). For a security
boundary, use a filter backend with `write_pins`.

A write echoes its full row only to a caller with the `retrieve` permission;
others get just `{"<pk>": …}` (one per bulk row). A single create also sends a
`Location` header pointing at the detail route.

An FK a body sets must name a row the target's global scopes show; an update
may resend the value the row already holds. To narrow it
further, add a backend for that field; it runs
against the target model, and any other row is a 422:

```rust
ViewSet::for_model(Comment::SCHEMA, &["id", "body", "post_id"])
    .related_filter("post_id", OwnedBy::column("author_id"))
```

#### `OwnedBy` — the shipped backend

Most owned resources need exactly one rule: *rows whose ownership column is the
caller*. Name the column and mount it.

```rust
use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};
use rustango::api::viewset::{OwnedBy, ViewSet};

let auth = JwtAuth::new(Config::default()); // one, also serving `auth.router()`
ViewSet::for_model(Note::SCHEMA, &["id", "body"])
    .filter_backend(OwnedBy::column("member_id"))
    .tenant_router("/api/notes")
    .layer(axum::middleware::from_fn_with_state(auth.clone(), require_bearer))
```

Any column works — `owner_id`, `member_id`, `author_id` — because the backend
takes the name rather than assuming a convention. It fails closed on the two
ways it can be wrong: an unauthenticated request and a column the model does not
have both match **nothing**, so a typo at mount time cannot turn into "no
predicates, return the table".

`OwnedBy` pins its column on writes: a create stores the caller whatever the body
says, an update never moves the row, and a write with no principal is a 403.

Superusers are not special by default; `.superuser_sees_all()` opts in, because
"admins see everything" is a product decision, not a framework one.

#### Scoping by an acting subject

Some apps sign in one account that acts for another row: staff working a
customer's record, a portal user tied to a person. `OwnedBy::subject(kind, column)`
scopes to that subject instead of the user, on the same actions and with the same
write pin.

```rust
use rustango::auth::{ActingSubject, Principal, SubjectResolver};
use rustango::tenancy::middleware::RouterAuthExt as _;

struct PortalCustomer;

impl SubjectResolver for PortalCustomer {
    async fn resolve(&self, p: &Principal, parts: &mut Parts) -> Option<ActingSubject> {
        let id = customer_of(p.user_id(), parts).await?; // your verified lookup
        Some(ActingSubject::new("customer", id))
    }
}

ViewSet::for_model(Invoice::SCHEMA, &["id", "customer_id", "total"])
    .filter_backend(OwnedBy::subject("customer", "customer_id"))
    .tenant_router("/api/invoices")
    .resolve_subject(PortalCustomer) // inside the auth layer
    .layer(axum::middleware::from_fn_with_state(auth.clone(), require_bearer))
```

The subject comes only from your `SubjectResolver`, mounted with
`resolve_subject` inside the auth layer. It runs once per signed-in request; a
header, a body field or an `ActingSubject` inserted by other code is never read.
No subject, or one of another kind, fails closed like a missing principal: an
empty list, a 404 on items and a 403 on writes. On a tenant route the resolver
runs only for a principal bound to the routed tenant, and the subject it gives
is read only on that tenant. For a `register_queryset_scope!`
hook, `ActingSubject::scope(parts, "customer", "customer_id")` gives the same
filter.

#### Where the identity comes from

[`Principal`] is the one identity type, resolved from whatever verified the
request — an explicit `Principal`, an `AuthenticatedUser` left by a session or
Bearer middleware, or an MCP agent token (which acts as the user who minted it).
It authenticates nothing itself; it only reads what a verifying middleware
already proved, so nothing may insert one without checking a credential first.

`require_bearer` is that middleware for a JSON API: it verifies the access token
against the resolved tenant, re-reads the user row (a deactivated account stops
working on the next request, not when the token expires), and inserts both
`AuthenticatedUser` and `Principal`. Use it as an extractor anywhere:

```rust
use rustango::auth::{OptionalPrincipal, Principal};

async fn mine(principal: Principal) -> String {          // 401 when absent
    format!("user {}", principal.user_id())
}

async fn home(OptionalPrincipal(who): OptionalPrincipal) -> String {
    who.map_or("anonymous".into(), |p| format!("user {}", p.user_id()))
}
```

#### Writing your own backend

When ownership is not a single column — a shared team, a soft-deleted row, a
window of dates — implement the trait and override `filter_with`, which receives
the request `Parts`:

```rust
use std::collections::HashMap;

use axum::http::request::Parts;
use rustango::core::{Filter, ModelSchema, Op, SqlValue, WhereExpr};
use rustango::auth::Principal;
use rustango::api::viewset::{match_nothing, ViewSetFilter};

struct OwnerFilter;

impl ViewSetFilter for OwnerFilter {
    // No principal in hand — fail closed. `vec![]` here would be *no filter*,
    // not a filter matching nothing, and would widen the query to every row.
    fn filter(&self, _p: &HashMap<String, String>, schema: &'static ModelSchema) -> Vec<WhereExpr> {
        vec![match_nothing(schema)]
    }

    fn filter_with(
        &self,
        parts: &Parts,
        _p: &HashMap<String, String>,
        schema: &'static ModelSchema,
    ) -> Vec<WhereExpr> {
        let Some(principal) = Principal::from_parts(parts) else {
            return vec![match_nothing(schema)];
        };
        vec![WhereExpr::Predicate(Filter::new(
            schema.field("owner_id").expect("owner_id").column,
            Op::Eq,
            SqlValue::from(principal.user_id()),
        ))]
    }
}

ViewSet::for_model(Note::SCHEMA, &["id", "body"])
    .filter_backend(OwnerFilter)
    .tenant_router("/api/notes")
```

`filter_with` defaults to `filter`, so a backend that does not need the request
— including the plain closure form — implements only `filter` as before.

`match_nothing` is the fail-closed branch, and it is worth using rather than
hand-rolling: it returns `col IS NULL AND col IS NOT NULL`, a contradiction that
binds no parameters and reads the same on every backend. The reason it is
exported at all is that the obvious substitute is an empty `Vec`, and in a
filter API `vec![]` means *no filter* — the opposite of what the branch is for.

---

## Mounting

Compose the ViewSet's router into your app. Single-tenant, static pool:

```rust
let api = urls::api()
    .merge(PostViewSet::router("/api/posts", pool.clone()))                          // macro
    .merge(ViewSet::for_model(Author::SCHEMA, &["id", "name"]).router("/api/authors", pool.clone())); // builder
```

Multi-tenant (no pool captured — each request resolves its tenant connection):

```rust
let api = urls::api()
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).tenant_router("/api/posts"));
```

`make:api_routes <app>` generates a per-app `api()` that gathers these
`.merge(...)` lines. It takes the pool, so mount it from `main.rs` with
`.nest_with("/api", |pool| myapp::<app>::api_routes::api(pool))`; the
`--tenant` one takes none and merges into `urls.rs`.

---

## Backend support

- **Builder + `router` / `tenant_router`** is **tri-dialect** — PostgreSQL,
  SQLite and MySQL — and is the recommended path.
- **The derive macro's `router(prefix, pool)`** takes `impl Into<rustango::sql::Pool>` — a `PgPool`, `MySqlPool`, `SqlitePool` or the `Pool` enum. It is not Postgres-only.
- **Serializer input + output** works on **all three backends** (the
  per-row render is tri-dialect).
- Filtering, search, ordering, the three pagination modes, permissions,
  throttling and bulk-create all work across the supported backends on the
  builder path.

---

## Try it

The end-to-end flow above mirrors the compilable `getting_started_blog` example
(Steps 12–13 of the [getting-started guide](getting-started.md)). The
framework's own live tests under `crates/rustango/tests/viewset_*.rs` are the
most complete runnable reference — including the serializer input/output tests.
They run on in-memory SQLite but need the matching feature flags, e.g.:

```bash
cd crates/rustango
cargo test --features sqlite,tenancy --test viewset_serializer_render_sqlite_live
cargo test --features sqlite,tenancy --test viewset_serializer_input_sqlite_live
cargo test --features sqlite,tenancy --test viewset_sqlite_live
```

---

## See also

- [Serializers](serializers.md) — shape the JSON a ViewSet sends and validates.
- [HTML views](html-views.md) — the server-rendered counterpart to this JSON API.
- [OpenAPI](openapi.md) — generate a spec + Swagger UI from your ViewSets.
- [URLs & routing](urls.md) — compose ViewSet routers into your app.
