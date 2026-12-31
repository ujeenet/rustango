# HTML views — server-rendered pages

An HTML view turns a model into **server-rendered web pages** — a list page, a
detail page, and create/edit/delete forms — from one declaration. It's the
**sibling of [ViewSets](viewsets.md)**: where a ViewSet emits JSON for API
clients, an HTML view emits a rendered page for a browser. Both are built from
the same `#[derive(Model)]`, and you can serve a model *both* ways at once.

There are five ready-made views — `ListView`, `DetailView`, `CreateView`,
`UpdateView`, `DeleteView` — one per page of a model's create/read/update/delete
flow. They render through [Tera](https://keats.github.io/tera/)
templates.

[![HTML views in Rustango: one model feeds ListView, DetailView and CreateView/UpdateView/DeleteView, each rendering a Tera template into a server-rendered page](img/html-views.png)](img/html-views.png)

> **New to a term here?** If *model*, *template*, *router* or *server-rendered* are
> unfamiliar, the [glossary](glossary.md) explains each in plain language.

> **Source:** `rustango::templates::views` (`ListView`, `DetailView`, `CreateView`,
> `UpdateView`, `DeleteView`, `TemplateView`, `RedirectView`) — behind the
> `template_views` feature (on by default).
>
> **Runnable version:** the API-vs-HTML example below is pinned by the
> framework test
> [`html_and_api_contrast_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/html_and_api_contrast_sqlite_live.rs)
> (`cargo test -p rustango --features sqlite --test html_and_api_contrast_sqlite_live`).
> The individual views are covered by `template_view.rs` and
> `template_views_context_object_name_sqlite_live.rs`.

## Table of contents

- [API views vs HTML views — which do you want?](#api-views-vs-html-views--which-do-you-want)
- [The five model views](#the-five-model-views)
- [ListView](#listview) · [DetailView](#detailview)
- [CreateView, UpdateView, DeleteView](#createview-updateview-deleteview)
- [Links between pages: named URLs](#links-between-pages-named-urls)
- [The Tera context](#the-tera-context) · [Filters and template checks](#filters-and-template-checks)
- [TemplateView and RedirectView](#templateview-and-redirectview)
- [Single-tenant vs multi-tenant](#single-tenant-vs-multi-tenant)
- [Serving one model both ways](#serving-one-model-both-ways)
- [Error pages](#error-pages)
- [Page helpers: flash messages, CSV and SEO files](#page-helpers-flash-messages-csv-and-seo-files)
- [See also](#see-also)

---

## API views vs HTML views — which do you want?

This is the first decision. Both turn a model into endpoints; they differ in
*what comes out* and *who's calling*.

| | **API view** — [ViewSet](viewsets.md) | **HTML view** — this guide |
|---|---|---|
| Module | `rustango::api::viewset` | `rustango::templates::views` |
| Sends back | **JSON data** | a **server-rendered HTML page** |
| Built for | SPAs, mobile apps, other services | browsers, server-rendered sites, admin-style CRUD |
| A "create" | `POST` JSON → `201` + the new object | `POST` a form → `303` redirect to a success page |
| On bad input | `422` + a field-keyed JSON error map | re-render the form with the errors shown |
| Reads a list as | a paginated JSON envelope | a `<table>`/loop in your template |
| Usually authed by | tokens / JWT / API keys | session cookies |

You don't have to choose globally — pick per resource, and you can mount **both
on the same model** (see [below](#serving-one-model-both-ways)). Rules of thumb:

- Building a **JSON backend** for a frontend framework or mobile app → ViewSet.
- Building a **server-rendered site** (the server returns HTML pages) → HTML
  views.
- Need both (a public API *and* internal CRUD pages) → mount both.

> Looking for the JSON side? It has its own deep-dive: [ViewSets — CRUD REST
> APIs](viewsets.md).

---

## The five model views

Each view is `for_model(SCHEMA)` plus a `.router(prefix, tera, pool)`. Mounting
them at the same `prefix` (say `/posts`) gives the classic CRUD URL set:

| View | Renders | Routes mounted | Default template |
|---|---|---|---|
| [`ListView`](#listview) | a paginated list | `GET <prefix>` | `<table>_list.html` |
| [`DetailView`](#detailview) | one row | `GET <prefix>/{pk}` | `<table>_detail.html` |
| [`CreateView`](#createview-updateview-deleteview) | a new-record form | `GET`/`POST <prefix>/new` | `<table>_form.html` |
| [`UpdateView`](#createview-updateview-deleteview) | a prefilled edit form | `GET`/`POST <prefix>/{pk}/edit` | `<table>_form.html` |
| [`DeleteView`](#createview-updateview-deleteview) | a confirm page | `GET`/`POST <prefix>/{pk}/delete` | `<table>_confirm_delete.html` |

`<table>` is the model's table name, so a `Post` (table `posts`) looks for
`posts_list.html`, `posts_detail.html`, and so on. Override any of them with
`.template("my_name.html")`.

### Let a command write them

`make:views` writes all five views for a model, with their templates:

```bash
cargo run -- make:views Post
```

It reads the fields of the model and leaves out secrets, mounts the pages at
`/<table>`, and prints what it did. The code is yours: read it, change it. Pages
that write are never open to everybody. See
[`make:views`](manage.md#makeviews-model---tenant----no-tenant---crate-path).

### Who may use a view

A model view refuses to mount until you say who may use it, so a page cannot
ship open by accident. Call one of these on every view:

| Call | Who gets in |
|---|---|
| `.allow_anonymous()` | anyone who reaches the router; put your own auth layer in front if it needs one ([example](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication)) |
| `.login_required()` | any signed-in user; others get `401` |
| `.permissions(&["posts.change"])` | a signed-in user with every codename; superusers pass |
| `.permissions_for_model()` | the model's codename: `view` for List and Detail, `add`, `change`, `delete` for the write views |

The last three need the `tenancy` feature and belong on `.tenant_router(..)`,
where the user comes from `require_auth` / `optional_auth` or the session cookie
and must belong to that tenant. On a fixed-pool `.router(prefix, tera, pool)`
only a user your own single-database auth layer put on the request counts; a
tenant's user is refused (403). With `permissions_for_model()`, a
`ListView` with `.bulk_actions(true)` needs `view`, `change` and `delete` for its
POST. To send anonymous visitors to a login page instead of a `401`, wrap the
router in `auth::decorators::login_required("/login")`.

The views run the same row rules as a ViewSet: `register_queryset_scope!`
scopes narrow every read and write, and the `view` hook hides rows (a `404` on
detail, edit and delete pages; left out of lists, bulk actions and FK display
names). The `add`, `change` and `delete` hooks refuse with a `403`, judged on
the row locked in the write's transaction, and a create or edit whose row would
leave the scopes or the `view` hook is a `403` that writes nothing. A
`delete_selected` that includes a refused row is a `403` as a whole. A form
may not point an FK at a row the target's scopes or `view` hook hide (a form
error). A list scans at most `view_hook_scan_cap` rows (default 2 000) for the
`view` hook; past it the page is a `400`.

---

## ListView

A paginated list page. You provide a template that loops over `object_list`;
the view handles paging, ordering, filtering and search from query params.

```rust
use rustango::templates::views::ListView;
use std::sync::Arc;

// Escapes every template, not only `.html` ones.
let tera = rustango::templates::extensions::html_tera_from_glob("templates/**/*")?;
let app = ListView::for_model(Post::SCHEMA)
    .page_size(20)                       // rows per page (?page=N to navigate)
    .order_by("published_at", true)      // default sort, true = DESC
    .filter_fields(&["status", "author_id"])  // ?status=published
    .filter_json_paths(&[("meta__lang", JsonAs::String)])  // ?meta__lang=en, exact only
    .search_fields(&["title", "body"])        // ?search=rust
    .allow_anonymous()                        // a public page
    .router("/posts", Arc::new(tera), pool);
```

A matching `posts_list.html` — note `object_list` and the pagination variables
the view stamps for you:

```html
<h1>Posts ({{ total }})</h1>
{% for post in object_list %}
  <article>
    <h2><a href="{{ url(name='post-detail', id=post.id) }}">{{ post.title }}</a></h2>
    <p>{{ post.body }}</p>
  </article>
{% endfor %}

{% if prev_page_url %}<a href="{{ prev_page_url }}">← prev</a>{% endif %}
page {{ page }} / {{ total_pages }}
{% if next_page_url %}<a href="{{ next_page_url }}">next →</a>{% endif %}
```

`prev_page_url` and `next_page_url` are query strings such as `?page=2&search=rust`. They keep the search, the filters, `?ordering=` and `?page_size=`, and are not set when there is no such page. Use them instead of writing `?page=` yourself: a hand-written link drops the filters when the reader turns the page.

`post-detail` is a route name; see [Links between pages](#links-between-pages-named-urls).

`?page=`, `?status=` and `?search=` work the same as on a ViewSet list — the
difference is purely that the result is a rendered page rather than a JSON
envelope. Use `.context_object_name("posts")` if you'd rather loop over `posts`
than `object_list` in the template.

The page size defaults to 20. A client may ask for `?page_size=N`, capped by
`.max_page_size(n)` (default 100); a page past row `.max_offset(n)` (default 10 000, `0` lifts it) answers 400. Any other page past the end
shows the last page. `.bulk_actions(true)` lets the list accept a
POST with an `action` field and the selected pks: `delete_selected` is built in,
`.action(...)` adds your own, and `.with_delete_confirmation(true)` shows a
confirm page first. `.with_fk_display(true)` adds a `<column>_display` value for
each foreign key, at one extra query per FK column per page. If the target's `display`
field is a secret, the value is the target's primary key. If the key is a secret too,
like the token of a session, the value is the word `set`, never the key. A foreign
key whose own column has a secret's name, like `token`, is left out of the rows, so
it has no `_display` either. Name it in `.fields(...)` to get both.

**`?ordering=` is the exception.** A `ListView`'s allowlist starts *empty*, so
the parameter is ignored until you name the sortable columns yourself:

```rust
fn post_list() -> ListView {
    ListView::for_model(Post::SCHEMA)
        .allow_anonymous()
        .ordering_fields(&["title", "published_at"])
}
```

Without that call the list falls back to the builder's own `.order_by(...)`, or
to PK-ASC so pagination stays deterministic. Only a single column is accepted,
with a leading `-` for descending; multi-column sorting needs a hand-rolled
handler.

---

## DetailView

One row, looked up from the URL. By default it matches the primary key
(`/posts/42`); point it at another column with `.lookup_field("slug")` for
pretty URLs (`/posts/my-first-post`). A missing row is a `404`.

```rust
use rustango::templates::views::DetailView;

let app = DetailView::for_model(Post::SCHEMA)
    .lookup_field("slug")          // GET /posts/{slug} instead of /posts/{id}
    .allow_anonymous()
    .router("/posts", Arc::new(tera), pool);
```

The template gets the row as `object`:

```html
<h1>{{ object.title }}</h1>
<p>{{ object.body }}</p>
<small>by author #{{ object.author_id }}</small>
```

---

## CreateView, UpdateView, DeleteView

The write side. Each handles a `GET` (render a form / confirm page) and a `POST`
(do the work, then **redirect**). The redirect-after-POST is the standard
**Post/Redirect/Get** pattern — it stops a browser refresh from re-submitting.

**CreateView** — `GET /posts/new` renders an empty form; `POST /posts/new`
inserts the row and `303`s to `success_url`:

```rust
use rustango::templates::views::CreateView;

let app = CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])  // the only fields a POST can set
    .success_url("/posts")         // where to send the browser after a save
    .permissions_for_model()       // `posts.add`
    .tenant_router("/posts", Arc::new(tera));
```

The field list is required. It is the write allow-list: the form renders only
these fields, and any other posted key (say `id=1`) is ignored. On
create, a listed field with a column default that the POST leaves out gets
that default.

**Every listed field is user input.** Here the browser posts `author_id`, so any
user can post as anyone. CreateView cannot set a field on the server yet: for a
field the server owns (the signed-in author), write your own handler. The [single-database example](#pages-in-a-single-database-app) below shows one.

The form template (`posts_form.html`) is shared with UpdateView. `is_update`
tells the two apart, and **`form`** carries both the fields and any validation
messages:

```html
<form method="post">
  {{ csrf_input | safe }}
  {% if form.errors.__all__ %}<p class="error">{{ form.errors.__all__ }}</p>{% endif %}
  {% for field in form.fields %}
    <label for="{{ field.name }}">{{ field.name }}</label>
    <input id="{{ field.name }}" name="{{ field.name }}" value="{{ field.value }}"
           {% if field.required %}required{% endif %}
           {% if field.max_length %}maxlength="{{ field.max_length }}"{% endif %}>
    {% if form.errors[field.name] %}
      <p class="error">{{ form.errors[field.name] }}</p>
    {% endif %}
  {% endfor %}
  <button>{% if is_update %}Save{% else %}Create{% endif %}</button>
</form>
```

A write the database refuses (a NOT NULL column the form leaves out, a CHECK) is a form-wide error under `form.errors.__all__`, not under a field; show it, or the page comes back with no message.

Two things are easy to get wrong here. `form.errors` maps a field name to **one
string**, not a list — `join` on it is an error. And there is no top-level
`errors` variable; iterating one is a Tera render failure, so the page returns
500 rather than showing the message.

`{{ csrf_input | safe }}` needs the filter: `html_tera` autoescapes every template, so without
it the token renders as text and every POST is rejected.

A form that uploads a file is `multipart/form-data`. It passes with `{{ csrf_input | safe }}` too, without JavaScript: put it **before** the file input, because only the first 64 KiB are searched for the token. See [Security](security.md#protecting-against-csrf).

**Validation.** Schema rules (type, `max_length`, NOT NULL…) are enforced
automatically. Add your own with a closure validator — on `Err`, the form
re-renders with the messages and a `422` status instead of saving:

```rust
use rustango::forms::FormErrors;

CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])
    .validator(|data| {
        let mut errs = FormErrors::default();
        if data.get("title").map_or(true, |t| t.len() < 5) {
            errs.add("title", "must be at least 5 characters");
        }
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    })
    .success_url("/posts")
    .permissions_for_model()
    .tenant_router("/posts", Arc::new(tera));
```

You can also reuse a `#[derive(Form)]` struct's validators with `.form::<F>()`
(validation-only for now — see the API docs).

**UpdateView** — `GET /posts/{pk}/edit` renders the same form prefilled from the
row (`object` is populated, `is_update` is `true`); `POST` updates and `303`s.

```rust
use rustango::templates::views::UpdateView;

UpdateView::for_model(Post::SCHEMA, &["title", "body"])
    .success_url("/posts")
    .permissions_for_model()       // `posts.change`
    .tenant_router("/posts", Arc::new(tera));
```

A listed field the POST leaves out keeps its stored value. The one exception is
a `bool`: browsers send nothing for an unticked checkbox, so it saves `false`.

A field sent back as the form showed it also keeps its stored value, so the
microseconds of a time or an empty text are not lost. New text is saved with LF line
breaks. When nothing changed, the user still goes to the success page.

The three form views refuse to mount on `rustango_orgs` and `rustango_org_hosts`:
they cannot check that a host is free. Use a ViewSet or the admin for those.

**DeleteView** — `GET /posts/{pk}/delete` renders a confirmation page
(`posts_confirm_delete.html`, with `object`); `POST` deletes and `303`s.

```rust
use rustango::templates::views::DeleteView;

DeleteView::for_model(Post::SCHEMA)
    .success_url("/posts")
    .permissions_for_model()       // `posts.delete`
    .tenant_router("/posts", Arc::new(tera));
```

Mount all five at the same prefix and you have full HTML CRUD:

```rust
let app = axum::Router::new()
    .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().tenant_router("/posts", tera.clone()))
    .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().tenant_router("/posts", tera.clone()))
    .merge(CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"]).permissions_for_model().success_url("/posts").tenant_router("/posts", tera.clone()))
    .merge(UpdateView::for_model(Post::SCHEMA, &["title", "body"]).permissions_for_model().success_url("/posts").tenant_router("/posts", tera.clone()))
    .merge(DeleteView::for_model(Post::SCHEMA).permissions_for_model().success_url("/posts").tenant_router("/posts", tera));
```

### Pages in a single-database app

The Create, Update and Delete examples above use `.permissions_for_model()` and `.tenant_router(..)`, which need the `tenancy` feature. An app with one database mounts the same views with `.router(prefix, tera, pool)`. In a `Cli` app the two arguments come from here:

- **The pool.** `Cli::nest_with` and `Cli::try_nest_with` call your function with the pool the server opened, so verbs such as `dbmigrate make` still run without a database.
- **The Tera.** Build it once with `html_tera_from_glob`. The glob is relative to the folder the app runs in, so put `templates/` in the project root, next to `Cargo.toml`. The generated Dockerfile copies `migrations/` and `config/` but not `templates/`: add `COPY templates /app/templates` (`make:views` adds it for you).
- **The login.** The simplest guard for pages that write is the login of the [admin](admin.md). `admin::Builder::protect` puts it in front of your own router: a visitor goes to the admin's login page and comes back, and only a superuser gets in. Build it with the prefix and the secret of the admin you mount:

```rust
let writes = rustango::admin::Builder::from_settings(pool, &settings)
    .admin_prefix("/admin")
    .with_session_auth(secret)
    .protect(writes); // your Router
```

This is a list page, a detail page and a "new post" form with its own handler, in `src/urls.rs`. The list and detail views are public. The form route has the Step 14 guard in front of it, so the handler can read the signed-in user, and the author comes from that user:

```rust
use std::sync::Arc;

use axum::extract::{Extension, Form, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use rustango::core::Model as _;
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::templates::tera::{Context, Tera, TeraResult};
use rustango::templates::views::{DetailView, ListView};
use serde::Deserialize;

use crate::blog::auth::{require_user_for_writes, CurrentUser};
use crate::blog::models::Post;

#[derive(Clone)]
struct Pages {
    pool: Pool,
    tera: Arc<Tera>,
}

#[derive(Deserialize)]
struct NewPost {
    title: String,
    body: String,
}

/// The pages: a list, a detail page and a "new post" form.
pub fn pages(pool: Pool) -> TeraResult<Router> {
    let tera = Arc::new(rustango::templates::extensions::html_tera_from_glob("templates/**/*")?);
    let state = Pages { pool: pool.clone(), tera: tera.clone() };

    let new_post = Router::new()
        .route("/posts/new", get(new_post_form).post(create_post))
        .layer(from_fn_with_state(pool.clone(), require_user_for_writes))
        .with_state(state);

    Ok(new_post
        .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera.clone(), pool.clone()))
        .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera, pool)))
}

/// `GET /blog/posts/new`: the form, with a CSRF token in the page.
async fn new_post_form(State(pages): State<Pages>, headers: HeaderMap) -> Response {
    let mut ctx = Context::new();
    let set_cookie = rustango::forms::csrf::stamp_into_context(&headers, &mut ctx);
    let Ok(html) = pages.tera.render("posts_new.html", &ctx) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = Html(html).into_response();
    if let Some(cookie) = set_cookie {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

/// `POST /blog/posts/new`: the author is the signed-in user, never a form field.
async fn create_post(
    State(pages): State<Pages>,
    Extension(user): Extension<CurrentUser>,
    Form(form): Form<NewPost>,
) -> Response {
    let mut post = Post {
        id: Auto::default(),
        title: form.title,
        body: form.body,
        status: "draft".to_owned(),
        author_id: user.id,
        published_at: Auto::default(),
        deleted_at: None,
    };
    match post.save(&pages.pool).await {
        Ok(_) => Redirect::to("/blog/posts").into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
```

The form, `templates/posts_new.html`:

```html
<form method="post">
  {{ csrf_input | safe }}
  <input name="title" required maxlength="200">
  <textarea name="body" required></textarea>
  <button>Create</button>
</form>
```

Add one line to the `Cli` chain in `src/main.rs`. The pages answer at `/blog/posts`; `posts_list.html` and `posts_detail.html` sit in `templates/` beside the form:

```rust
.try_nest_with("/blog", urls::pages)
```

- A hand-written handler has no `csrf_input` until it calls `stamp_into_context`, and it must send back the cookie that call returns. The POST itself is checked by the CSRF layer (`Cli::with_csrf()`, `csrf` feature).
- `require_user_for_writes` is the Bearer-token guard from Step 14, so it suits a client that can set a header (`fetch`, HTMX). A plain browser form sends no token: for those, put your session login in front of the route instead ([Sessions](auth-sessions.md)) and read the user from the request the same way.

---

## Links between pages: named URLs

The pages of a model link to each other: the list to each row, a row to its
edit and delete pages, a saved form to the new row. Give each page a name once
with `register_url!`, next to the views, and build every link from the name.
Change a prefix and every link follows. [URL names & reverse](urls.md) has the
full API.

```rust
use rustango::register_url;

register_url!("post-list", "/posts");
register_url!("post-create", "/posts/new");
register_url!("post-detail", "/posts/{id}");
register_url!("post-update", "/posts/{id}/edit");
register_url!("post-delete", "/posts/{id}/delete");
```

`register_url!` only names a pattern; it does not mount a route. Keep the
patterns equal to the prefix you pass to `.router(...)`.

**In templates**, `url(name=..., <param>=...)` builds the link. `html_tera()`
has the function already. The list page:

```html
<a href="{{ url(name='post-create') }}">New post</a>
{% for post in object_list %}
  <a href="{{ url(name='post-detail', id=post.id) }}">{{ post.title }}</a>
{% endfor %}
```

The detail page and the delete confirmation:

```html
<a href="{{ url(name='post-update', id=object.id) }}">Edit</a>
<a href="{{ url(name='post-delete', id=object.id) }}">Delete</a>
<a href="{{ url(name='post-list') }}">All posts</a>
```

```html
<form method="post">
  {{ csrf_input | safe }}
  <p>Delete "{{ object.title }}"?</p>
  <button>Delete</button>
  <a href="{{ url(name='post-detail', id=object.id) }}">Cancel</a>
</form>
```

**After a save**, `success_url` takes a name too. A create can send the browser
to the new row's page:

```rust
CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])
    .success_url("post-detail")    // /posts/<the new id>
    .permissions_for_model()
    .tenant_router("/posts", tera.clone());
UpdateView::for_model(Post::SCHEMA, &["title", "body"])
    .success_url("post-detail")    // back to the edited post
    .permissions_for_model()
    .tenant_router("/posts", tera.clone());
DeleteView::for_model(Post::SCHEMA)
    .success_url("post-list")
    .permissions_for_model()
    .tenant_router("/posts", tera);
```

How `success_url` is read:

- A same-site path (`/posts`, `/posts/{pk}`) is used as a path, as before.
  Anything else is a route name.
- The name's params are filled from the row. `{pk}` is the primary key, and so
  is `{id}` (or the `id` field, when the model has one). Any other `{field}`
  takes that field's value from the saved row, on a create only: after an
  update or a delete only the primary key is known.
- Values are percent-encoded, so a `/` in a value stays in its segment.
- Under `tenant_router`, a name gives its registered pattern as is: no
  tenant prefix is added. That fits host and subdomain tenancy. With
  path-prefix tenancy, use a relative path such as `./{pk}` instead.

Errors fail closed. The browser never gets a raw name as its `Location`:

| Problem | Found | Result |
|---|---|---|
| The name is not registered (a typo, or an off-site URL such as `https://…`) | when the router is built | panic naming the view and the name |
| A param matches no field (`{slug}` on a model without `slug`) | when the router is built | panic |
| A param other than `{pk}` / `{id}` on `UpdateView` or `DeleteView` | when the router is built | panic |
| A param is empty (NULL) on the saved row | after the insert | logged 500, no `Location`; the row is saved |
| A filled URL leaves the site (a `{*rest}` value that starts with `/`) | after the write | logged 500, no `Location` |
| A name with params on a model with a composite primary key | when the router is built | panic |
| A bad `url(...)` call in a template (unknown name, missing param) | when the page renders | logged 500 |

---

## The Tera context

Every view stamps a consistent context so templates port cleanly between them:

| View | Variables available in the template |
|---|---|
| `ListView` | `object_list` (the page's rows), `page`, `page_size`, `total`, `total_pages`, `has_next`, `has_prev`, `page_marks`, `prev_page_url` / `next_page_url`, `ordering`, `filters`, `search` (and `bulk_actions` when on) |
| `DetailView` | `object` (the row) |
| `CreateView` | `form` (`.fields`, `.errors`), `is_create` (true), `is_update` (false) — **no `object`** |
| `UpdateView` | `form` (`.fields`, `.errors`), `object` (the listed fields, the primary key and any `.context_fields()`), `pk`, `is_create` (false), `is_update` (true) |
| `DeleteView` | `object` (the row to confirm) |

Rows are exposed as plain maps keyed by column name (`{{ post.title }}`), with
SQL `NULL` as `null`, which renders as empty text. Use `.context_object_name("posts" / "post")` to
add a friendlier alias alongside `object_list` / `object`.

Each entry in `form.fields` carries `name`, `column`, `ty`, `required`, `nullable`,
`max_length` and `value`. `form.errors` is keyed by field name and holds one
message per field, not a list. With `LocaleMiddleware`, every page also has
[`LANG` and `LANG_DIR`](i18n.md#the-language-in-templates-lang-and-lang_dir). Every view also stamps `csrf_token` and
`csrf_input`, and every view router rejects a POST without a matching token.

A checkbox and a `blank` string are never `required`, nor is a field with a
`default` on a create form: sent empty, it takes the column default.

`CreateView` stamps no `object`, so `{{ object.title }}` on a create form is
undefined rather than empty — use `{{ field.value }}` from `form.fields`, which
is populated on both.

### Filters and template checks

Templates render with Tera 2 (`rustango::templates::tera` re-exports it).
`html_tera()` escapes every template and already holds rustango's filters and
functions (`url`, `querystring`, `localtime`, `json_encode`, `filesizeformat`,
`striptags`, `pluralize`, …) and every filter you register with
`register_template_filter!`. `html_tera_from_glob(glob)` is the same plus your files.

Tera checks every filter, function and test name when a template loads, so a
filter must exist before the templates do. Register app-wide filters with the
macro:

```rust
use std::collections::HashMap;
use serde_json::Value;

fn shout(value: &Value, _args: &HashMap<String, Value>) -> rustango::templates::extensions::Result<Value> {
    Ok(Value::String(value.as_str().unwrap_or("").to_uppercase()))
}
rustango::register_template_filter!("shout", shout);
```

A filter that needs runtime state (the translator, an asset manifest) goes on
the `html_tera()` value first; then call
`rustango::templates::extensions::load_glob(&mut tera, "templates/**/*")`.

Some helpers return HTML, such as a badge or an icon. `adapt_filter_safe` and
`adapt_function_safe` register a closure whose text is printed as HTML, so the
template needs no `| safe`:

```rust
use rustango::templates::extensions::{adapt_filter_safe, html_tera, load_glob};
use rustango::text::html_escape;

let mut tera = html_tera();
tera.register_filter("badge", adapt_filter_safe(|value, _args| {
    let text = html_escape(value.as_str().unwrap_or(""));   // escape first
    Ok(format!(r#"<span class="badge">{text}</span>"#).into())
}));
load_glob(&mut tera, "templates/**/*")?;
```

```html
{{ post.status | badge }}
```

> **Warning.** Use the safe pair only for HTML you built yourself, with every
> value in it escaped. If you return a visitor's text as it is, that visitor can
> run scripts in the pages of your other users. For plain text use
> `adapt_filter` and `adapt_function`; they are always escaped.

`rustango::templates::default_filters::FILTERS` lists every built-in filter by template name; `register_filters` installs them all.

Tera 2 dropped some Tera 1 built-ins (`date`, `slice`, `urlencode`, `slugify`,
`json_encode`, …), renamed others (`linebreaksbr` is `newlines_to_br`), and
takes named arguments (`default(value="")`, `truncate(length=20)`).
[UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lists every change. rustango's `json_encode`
escapes `<`, `>` and `&`, so `{{ data | json_encode | safe }}` inside a
`<script>` cannot close it.

`cargo run -- check --templates` loads your templates without a database and
prints each syntax error and unknown name with its file and line
([manage check](manage.md#check---deploy)).

---

## TemplateView and RedirectView

Two model-free helpers for the pages every site has:

**TemplateView** — render a static template with a fixed context (an "about"
page, a landing page). No model, no database:

```rust
use rustango::templates::views::TemplateView;

let app = TemplateView::new("about.html")
    .context_value("title", "About us")
    .router("/about", Arc::new(tera));
```

**RedirectView** — a permanent or temporary redirect at a URL (for moved pages):

```rust
use rustango::templates::views::RedirectView;

let app = RedirectView::to("/posts").router("/old-posts");
```

It answers `302 Found`; `.permanent()` makes it `301`.

**FormView** — a form with no model. `FormView::<ContactForm>::for_form(handler)`
renders a `#[derive(Form)]` form on GET (template `form.html` by default). On POST
it validates and calls your async handler; `Ok(())` redirects with `303`, and
`Err(msg)` re-renders the form. Invalid input re-renders it with a `422`. Its
context is `errors` (a list per field; form-wide errors under `__all__`) and
`values`. Like every view here, `.success_url` defaults to `/`.

---

## Single-tenant vs multi-tenant

Every model view ships two router constructors — same builder, pick the one that
matches how your app manages database connections:

- **`.router(prefix, tera, pool)`** — single-tenant; captures one pool at mount
  time. The Create, Update and Delete examples above use `.tenant_router`; for one database see [Pages in a single-database app](#pages-in-a-single-database-app).
- **`.tenant_router(prefix, tera)`** — multi-tenant; resolves a per-request
  connection from the [`Tenant`](tenancy.md#how-a-request-finds-its-tenant) extractor. Available with the
  `template_views` + `tenancy` features. Templates port between the two
  unchanged.

This mirrors the ViewSet split (`router` vs `tenant_router`).

---

## Serving one model both ways

You're not limited to one front door. Mount a JSON API *and* HTML pages over the
same model and pool — a public API for clients, server-rendered pages for
people:

```rust
use rustango::api::viewset::ViewSet;
use rustango::templates::views::{ListView, DetailView};

let app = axum::Router::new()
    // JSON for API clients:
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).read_only().router("/api/posts", pool.clone()))
    // HTML pages for browsers:
    .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera.clone(), pool.clone()))
    .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().router("/posts", tera, pool));
```

Now `GET /api/posts` returns the paginated JSON envelope and `GET /posts`
returns a rendered HTML list — same rows, same pool, two shapes. This exact
setup is what the [backing test](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/html_and_api_contrast_sqlite_live.rs)
asserts.

## Error pages

When somebody opens a page that does not exist, they should see a page, not a
line of JSON. Rustango does this for you: a *page load* in a browser that ends
in an error (a 4xx or 5xx status) gets a small, styled page. A page load is a
click on a link, an address typed in the address bar, or a form sent the plain
way. It is **on by default** in `server::Builder`, `AppBuilder` and `Cli`, and
needs the `template_views` feature.

All other answers stay exactly as they are: for `fetch` and htmx requests, for
API clients, for images and scripts, for `HEAD`, and for an HTML error page
your app made itself. A 5xx page never shows what broke; that is in your log.

### Changing it or turning it off

| `[errors] enabled` | In code | What you get |
|---|---|---|
| not set | nothing | Pages for page loads only |
| `true` | `.error_pages(ErrorPagesLayer::new())` | Also: fragments for htmx, and your own HTML error bodies are replaced |
| `false` | `.error_pages(None)` | No pages |

```toml
[errors]
enabled = false
```

What you set in code wins over the settings.

### Your own setup

On the multi-tenant server, the layer wraps everything: your api, the tenant
login, the tenant admin, the operator console and the framework's own layers.
Give it your templates like this:

```rust
use std::sync::Arc;
use rustango::http::error_pages::ErrorPagesLayer;

let tera = Arc::new(rustango::templates::extensions::html_tera_from_glob("templates/**/*.html")?);
let app = rustango::server::Builder::from_env().await?
    .api(my_app::urls::api())
    .error_pages(ErrorPagesLayer::new().templates(tera));
```

`AppBuilder::error_pages` and `Cli::error_pages` do the same for a single-pool
app. Add `.navigation_only()` to the layer to keep it to page loads. On a router of
your own, mount it with `ErrorPagesRouterExt` and add the 404 fallback:

```rust
use rustango::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _};

let app = Router::new()
    .route("/projects", get(projects))
    .fallback(rustango::http::error_pages::not_found)
    .error_pages(ErrorPagesLayer::new().templates(tera.clone()));
```

With a config file, use the `[errors]` section instead:

```toml
[errors]
enabled = true            # unset: pages only for page loads in a browser
templates = "templates"   # template root holding errors/404.html etc.; default "templates"
htmx_target = "#flash"    # HX-Retarget for htmx errors; default "#flash", "" sends none
```

An `errors` folder in `templates` that does not exist is skipped quietly; one that does
not parse logs a warning. Either way the built-in pages are used.

`cargo rustango new` writes `[errors] enabled = true` into
`config/default.toml`, so a new project has the htmx fragments too.

### What each client gets

This is with `enabled = true` or `ErrorPagesLayer::new()`. In the default, only
the first row applies, and only to bodies that are empty, plain text, or JSON
with a `Message`.

| Request | Response |
|---|---|
| Browser navigation (`Accept: text/html`, no `HX-Request`) | Full HTML page |
| htmx (`HX-Request`) | HTML fragment, plus `HX-Retarget: <htmx_target>` and `HX-Reswap: innerHTML show:window:top` |
| Any other client (`fetch`, curl) | The body unchanged; an empty body gets the message as plain text |
| JSON / problem+json body | Unchanged, unless it carries a `Message` and a browser or htmx asked |
| `HEAD` | Unchanged |
| A response marked `rustango::http::error_pages::KeepBody` | Unchanged |

**With `enabled = true`, a `text/html` error body is replaced too**, unless the response is marked
`KeepBody`: mark any HTML error page you build yourself.

Only text bodies (`text/plain`, `text/html`, none) and JSON with a message are
replaced; images and other types pass through. A dressed response keeps its
status and headers (`Retry-After` too). Every 4xx/5xx the layer sees, passthroughs
included, gets `Vary: Accept, HX-Request`, merged with the handler's own.

### Templates

The first template that exists in your Tera wins:

1. `errors/<code>.html`, e.g. `errors/404.html`
2. `errors/4xx.html` or `errors/5xx.html`
3. `errors/default.html`
4. the built-in page

htmx fragments use `errors/partial.html`, then the built-in fragment. A
template that fails to render is logged and the built-in page is used; an
error page never comes back empty.

`templates/errors/404.html`:

```html
{% extends "base.html" %}
{% block content %}
<section class="error">
  <h1>{{ code }} · {{ title }}</h1>
  <p>{{ message }}</p>
  <p>Nothing at <code>{{ path }}</code>.</p>
  {% if user %}<p>Signed in as {{ user.username }}.</p>{% endif %}
  <a href="/">Back to the start</a>
</section>
{% endblock content %}
```

`templates/errors/5xx.html`:

```html
{% extends "base.html" %}
{% block content %}
<section class="error">
  <h1>{{ title }}</h1>
  <p>{{ message }}</p>
  <form method="post" action="/feedback">{{ csrf_input | safe }}
    <button>Tell us what you were doing</button>
  </form>
</section>
{% endblock content %}
```

Context:

| Key | Value |
|---|---|
| `code` | The status, e.g. `404` |
| `title` | A short title per status ("Not found") |
| `message` | What went wrong, for the user (see below) |
| `path` | The request path |
| `user` | `{ username, is_superuser }` of the signed-in tenant user, or null |
| `username`, `is_superuser` | The same, flat |
| `csrf_token`, `csrf_input` | A CSRF token and its hidden input, under your CSRF layer's cookie name. The cookie is set only when the template uses them |
| `error_id` | The id of the log line when the admin logged the error, or `""` |
| `csp_nonce` | This request's CSP nonce, or `""` |
| `LANG`, `LANG_DIR` | The visitor's language and its text direction, when `LocaleMiddleware` ran |
| `brand_name`, `brand_logo_url`, `brand_css`, `theme_mode` | From `[brand]` |

`user` needs the `tenancy` feature and a tenant host; elsewhere it is null.
Templates are per app: every tenant gets the same ones.

### The built-in page

Self-contained HTML: no CDN, no script, inline CSS with the request's CSP
nonce, the admin's theme tokens (light and dark). With `[errors]` in settings
it shows `[brand] name` and `logo_url`; `primary_color` and `theme_mode` set
the colours (they need the `tenancy` feature, whose brand code it reuses).
`ErrorPagesLayer::brand(&settings.brand)` does the same in code.

### The message

A handler gives words for the page with `rustango::http::error_pages::Message`, a
response extension, or with `PageError`, which carries one:

```rust
use rustango::http::error_pages::{Message, PageError};

async fn project(Path(slug): Path<String>) -> Result<Html<String>, PageError> {
    let project = find_project(&slug)
        .await
        .map_err(PageError::server)?            // logged; the page says something generic
        .ok_or_else(|| PageError::not_found("No project with that name."))?;
    Ok(Html(render_project(&project)))
}

async fn archived() -> impl IntoResponse {
    (StatusCode::GONE, Message::new("This project was archived."))
}
```

Without a `Message`, a 4xx `text/plain` body of up to 2 KiB is the message
(axum's rejections, the CSRF check), else the status's default text. The first
letter is upper-cased.

A 5xx never shows its cause: the page uses the generic text, and
`PageError::server(e)` logs `e` and sends the same opaque body as every other
5xx. Only when `RUSTANGO_DISCLOSE_ERRORS` is set does a 5xx page show its
message or body, the same rule as every 5xx body in the framework.

`PageError::forbidden(msg)` and `PageError::new(status, msg)` cover other
statuses. `ErrorPagesLayer::htmx_swap(..)` changes the `HX-Reswap` value.

### What is covered

In the servers, the layer sits inside the
security headers and outside everything else, so it dresses:

- unknown paths and unknown hosts (404), and 405s;
- the panic guard's 500;
- the CSRF layer's 403, showing its reason;
- `login_required_or_401` / `*_or_403` gates (401, 403);
- the body limit (413), request timeout (504), rate limit and login throttle (429);
- axum's rejections (400, 415, 422);
- a missing, hidden or refused row and a bad request in the generated views
  (list, detail, create, update, delete, bulk actions), and their access gates;
- every JSON error of the admin, the tenant admin and the operator console;
- the IP filter (403), maintenance mode (503) and a tenant that is starting or in
  maintenance (503).

A hidden row and a missing row get the same page, as they get the same JSON.
Your own API handlers are not in this list: an `ApiError` stays JSON, also in a
browser, until you add a `Message`.

Pages that carry their own controls keep their look: every HTML error page of
the admin, the tenant admin, the operator console and the generic views, such
as a form shown again with its error, the "admin access required" page (it has
a sign-out form) and the "table not migrated" page.
Mark any response of your own with `KeepBody` to do the same.

### Migrating from a hand-written error middleware

An app that had its own `error_pages` middleware can delete:

- the middleware (`from_fn(error_pages)`) and its `.fallback(not_found)`;
- its title/message table: `rustango::http::error_pages::error_words` is the same table;
- its private message extension: return `PageError` or `Message`;
- the header/extension cloning it did to stamp CSRF and find the user.

Keep `templates/error.html` as `templates/errors/default.html` and the htmx
alert as `templates/errors/partial.html`; the context keys are the same.

---

## Page helpers: flash messages, CSV and SEO files

Small pieces that most sites need sooner or later. Each is a plain function or a layer you wire in; nothing is mounted for you.

### Flash messages

A flash message is a note that shows once, such as "Saved." The handler stores it in a signed cookie, redirects, and the next page reads and clears it. The signature means a visitor cannot write their own.

```rust
use rustango::http::messages;

const SECRET: &[u8] = b"load this from your secret store";

// After a save: stage the message and redirect, in one call.
async fn save(headers: axum::http::HeaderMap) -> axum::response::Response {
    messages::redirect_with_success(SECRET, &headers, "Saved.", "/items")
}
```

`redirect_with_info`, `redirect_with_warning` and `redirect_with_error` do the same at other levels. On the page that shows it, `stamp_into_context(SECRET, &headers, &mut ctx)` puts a `messages` list into the Tera context and returns the cookie that clears it. Send that cookie back, or the notes show twice:

```html
{% for msg in messages %}
  <div class="message message--{{ msg.level }}">{{ msg.body }}</div>
{% endfor %}
```

The cookie is `HttpOnly` and `SameSite=Lax`, but not `Secure`. Keep secrets out of message text and end TLS in front of the app.

### CSV downloads

`CsvResponse` makes the browser offer a "Save as" box. Build the body with `csv_from_json_rows`, which quotes fields and also defuses cells that start with `=`, `+`, `-` or `@` (also the wide Japanese forms), a tab or a line break, so a spreadsheet cannot run them as formulas.

```rust
use rustango::http::csv_response::CsvResponse;
use rustango::text::csv::csv_from_json_rows;
use serde_json::json;

async fn export() -> CsvResponse {
    let rows = vec![json!({"id": 1, "name": "Alice"}), json!({"id": 2, "name": "Bob, Jr."})];
    CsvResponse::new(csv_from_json_rows(&["id", "name"], &rows)).filename("users.csv")
}
```

`.inline()` shows the file in the browser instead. `CsvResponse` needs the `admin` feature; `CsvWriter` (`headers`, `row`) is always there.

### Sitemaps and feeds

These two only build the XML text. You add the route and set the `Content-Type` (`application/xml` for a sitemap, `application/rss+xml` or `application/atom+xml` for a feed).

```rust
use rustango::templates::sitemaps::{render_sitemap, ChangeFreq, SitemapEntry};
use rustango::templates::syndication::{render_rss, Feed, FeedItem};

let sitemap = render_sitemap(&vec![
    SitemapEntry::new("https://example.com/articles/hello")
        .with_changefreq(ChangeFreq::Weekly)
        .with_priority(0.8),
]);

let feed = Feed {
    title: "Example blog".into(),
    link: "https://example.com/".into(),
    description: "Latest articles.".into(),
    language: Some("en".into()),
    last_build_date: None,
    items: vec![FeedItem::new("Hello", "https://example.com/articles/hello")],
};
let rss = render_rss(&feed); // render_atom(&feed) for Atom
```

A site with many pages splits the sitemap: `render_sitemap_index` writes the index file that points at the parts. Use full URLs; crawlers refuse relative ones.

### Flat pages and redirects

For "About" and "Privacy" pages that never change, fill a `FlatPageMap` and mount `flatpages_middleware`. For retired URLs, fill a `RedirectMap` and mount `redirects_middleware`. Both match the exact path and let every other request through.

```rust
use axum::{middleware::from_fn_with_state, Router};
use rustango::http::redirects::{redirects_middleware, RedirectMap};
use rustango::templates::flatpages::{flatpages_middleware, FlatPage, FlatPageMap};
use std::sync::Arc;

let pages = Arc::new(FlatPageMap::new().add("/about", FlatPage::new("About", "<h1>About us</h1>")));
let moved = Arc::new(RedirectMap::new().add_permanent("/old-blog", "/blog"));

let app: Router = Router::new()
    .layer(from_fn_with_state(pages, flatpages_middleware))
    .layer(from_fn_with_state(moved, redirects_middleware));
```

`add_permanent` sends a `301`, `add` a `302`. A request other than GET or HEAD gets `308` or `307`, so its body survives. The query string is kept. A flat page body is sent as it is, so never put unescaped user text in it, and only build the redirect map from values you control: a destination that comes from a visitor is an open redirect.

---

## See also

- [ViewSets — CRUD REST APIs](viewsets.md) — the JSON/API counterpart, in depth.
- [Admin](admin.md) — the auto-generated admin is built on these same views.
- [URLs & routing](urls.md) — how to compose these routers into your app.
- [Serializers](serializers.md) — shape the JSON when you go the API route.
