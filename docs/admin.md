# The admin

> **Watch the demo:** [The admin in 8 minutes](https://www.youtube.com/watch?v=JYdRTRmiBA0): two models with an admin block, migrations and demo data, sign-in, filters, a form error fixed and saved, a bulk action, and a staff admin with fewer permissions.

**Rustango** generates a complete admin UI from your models — a ready-made
back-office for your data, with **zero per-model boilerplate**. Add
`#[derive(Model)]`, mount the admin once, and every model gets
a list view with search, filters, sorting, pagination and bulk actions; a
create/edit form grouped into fieldsets; inline child editing; a per-row audit
trail; and a live model reference. Everything below is configured declaratively
in an `admin(...)` block on the derive, or with a handful of `Builder` methods
and module-scope registration macros.

[![The auto-generated admin: a posts list with filter facets, search, bulk actions, and pagination — all from one `admin(...)` block](img/admin.png)](img/admin.png)

> **Source:** `rustango::admin` (the `admin(...)` derive options, the `Builder`
> API, and the registration macros) — behind the `admin` feature (on by
> default).
>
> **Runnable version:** every feature on this page is exercised in a tested,
> compilable example at
> [`crates/rustango/examples/admin_demo`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/admin_demo).
> The screenshots on this page are that example. If a snippet looks off, diff
> against it.

> **New to a term here?** *model*, *fieldset*, *audit trail* — see the
> [glossary](glossary.md).

---

## Table of contents
- [Mount it](#mount-it) · [The home page](#the-home-page)
- [Configure a model: the `admin(...)` block](#configure-a-model-the-admin-block)
- [The list view](#the-list-view) — columns, search, filters, date hierarchy, sorting, pagination
- [The change form](#the-change-form) — fieldsets, widgets, FK editing, prepopulated & readonly fields
- [Inlines](#inlines) · [Bulk actions](#bulk-actions) · [Audit trail](#audit-trail)
- [Computed columns & custom filters](#computed-columns-and-custom-filters)
- [Custom views, querysets & permissions](#custom-views-querysets-and-permissions)
  - [Tables made at run time](#tables-made-at-run-time)
- [Authentication](#authentication) · [Staff access](#staff-access) · [Theming & branding](#theming-and-branding)
- [`Builder` reference](#builder-reference) · [Routes reference](#routes-reference)
- [The model reference (`__docs`)](#the-model-reference) · [Try the example](#try-the-example)

---

## Mount it

> **The admin is open by default.** It auto-discovers and serves *every* model —
> list, create, edit, delete — with no authentication until you add it. Don't
> expose it publicly before wiring login: see [Authentication](#authentication)
> below.

The admin is an `axum::Router` you build from a database pool and nest under a
path:

```rust
use rustango::admin;

let admin_router = admin::Builder::new(pool.clone())
    .title("Admin Demo")
    .subtitle("rustango auto-admin showcase")
    .admin_prefix("/admin")          // MUST match the nest path below
    .build();

let api = axum::Router::new().nest("/admin", admin_router);
```

The auto-admin discovers every `#[derive(Model)]` in your binary **automatically**
via the `inventory` registry — you don't register models one by one. Open
`http://localhost:8080/admin` and they appear grouped in the sidebar.

> **`admin_prefix` must equal the nest path.** The admin builds its links and
> form actions from `admin_prefix` (default `/__admin`). If you nest at `/admin`
> but leave the default prefix, every link 404s. Set them the same.

> **Linking the registry in.** Inventory registration only links into the final
> binary if the model types are referenced somewhere. A library crate whose
> models aren't otherwise used may need a `let _ = std::any::type_name::<Post>();`
> nudge in `main` (the example does this) — otherwise the linker drops them and
> they never appear.

### The home page

The admin root (`GET /<prefix>`) lists every registered model, grouped by app,
with each model's table name and field count — plus a **Recent actions** feed
of the latest audited changes.

[![The admin home: every registered model grouped by app with table and field counts, and a recent-actions activity feed](img/admin-home.png)](img/admin-home.png)

---

## Configure a model: the `admin(...)` block

Everything about how a model appears is set in an `admin(...)` block on the
derive. Here's the showcase `Post` from the example, which exercises almost
every knob:

```rust
#[derive(Model, Clone, Debug)]
#[rustango(
    table = "posts",
    display = "title",
    admin(
        list_display       = "id, title, author_id, status, view_count, published_at",
        list_display_links = "id, title",
        list_filter        = "status, author_id",
        search_fields      = "title, body",
        search_help_text   = "Search posts by title or body",
        ordering           = "-published_at",
        list_per_page      = 10,
        date_hierarchy     = "published_at",
        fieldsets          = "Content: title, slug, body, status | Publishing: author_id, published_at, view_count",
        actions            = "publish, archive",
    ),
    audit(track = "title, body, status"),
)]
pub struct Post { /* … */ }
```

`display = "title"` (on the model, outside `admin(...)`) sets the human label
used wherever a row is referenced — FK columns in other models' lists, the
breadcrumb, the detail-page title.

### Every `admin(...)` option

A misspelled field name does not compile. Only `list_display` is not checked,
because it may name a computed column.

| Key | Example | What it does |
|---|---|---|
| `list_display` | `"id, title, status"` | Columns shown in the list, in order. FK columns render the target's `display` value. Computed columns (see below) can be named here. Empty = every scalar field. |
| `list_display_links` | `"id, title"` | Which `list_display` cells link to the detail page. Must be a subset of `list_display`. |
| `list_filter` | `"status, author_id"` | Right-rail facet cards — distinct values + counts, click to filter. Works on scalar and FK columns. |
| `search_fields` | `"title, body"` | Fields the `?q=` search box matches (case-insensitive `ILIKE`/`LIKE`). |
| `search_help_text` | `"Search by title"` | Caption rendered beside the search box. |
| `ordering` | `"-published_at, id"` | Default sort, until someone clicks a header. `-` prefix = DESC; bare = ASC. Multiple keys comma-separated. |
| `list_per_page` | `10` | Page size (default 50). |
| `date_hierarchy` | `"published_at"` | Year → month → day drill-down strip above the list, on a Date/DateTime column. |
| `fieldsets` | `"Content: title, body \| Meta: status"` | Group the change form into titled sections. Pipe `\|` separates sections, comma separates fields; the `Title:` legend is optional. |
| `actions` | `"publish, archive"` | Bulk actions offered in the list's action picker (each needs a registered handler — see [Bulk actions](#bulk-actions)). |
| `readonly_fields` | `"created_at"` | Fields rendered as text (no input) on the change form. |
| `raw_id_fields` | `"author_id"` | FK fields edited via a raw id input + lookup link, not a `<select>`. |
| `autocomplete_fields` | `"author_id"` | FK fields always edited via a typeahead backed by the target's `__autocomplete` endpoint. Targets with over 100 rows get it by themselves. |
| `prepopulated_fields` | `"slug:title"` | Auto-fill a field by slugifying another as you type (`target:source`; combine sources with `+`). |
| `list_select_related` | `"all"` / `"none"` / `"author_id"` | Controls auto-JOIN of FK columns in the list query. `"all"` (default) joins every FK; `"none"` disables; a CSV restricts to named FKs. |
| `formfield_overrides` | `"status:textarea"` | Override a field's form widget (`field:widget`) — see the [widget table](#form-widgets). |
| `actions_on_top` | `true` | Render the bulk-action bar above the list (default `true`). |
| `actions_on_bottom` | `false` | Render a second action bar below the list (default `false`). |

---

## The list view

`GET /<prefix>/<table>` renders the list. From the single `admin(...)` block
above you get sortable columns, a search box with help text, the status/author
facet cards with live counts, the date drill-down, pagination at 10/page, and
the publish/archive action picker.

**Filtering.** Click any value in a `list_filter` facet card to scope the list;
the active filter shows as a chip with a **clear** link, and the row count and
facet counts update. Filters, search, sorting and the date hierarchy all
compose in the query string and can be combined. `?<field>=` works only on a
`list_filter`, displayed, FK or inline-parent column, never a secret one, and
`?<field>__isnull=1` lists the NULL rows, `?<field>__isempty=1` the empty-text ones.

A facet card shows up to 15 values; the rest collapse into a "+N more" link
(`?facet_show_all=<field>`), which lists at most 200.

[![The posts list filtered by status=published: an active filter chip, the matching facet highlighted, search box, and the bulk-action picker](img/admin-list-filtered.png)](img/admin-list-filtered.png)

**Sorting.** The list starts in the order of the admin `ordering` config. Click a
column header to sort by it. The first click sorts ascending, the second descending,
the third goes back to the default order. An arrow marks the sorted column.
On a phone there is no header row, so a **Sort by** menu does the same.

The order is in the address: `?sort=title`, or `?sort=-title` for descending. It
works together with search, filters and pages, and rows with the same value stay in
primary-key order. Good to know:

- Only listed columns sort. A computed column, a dotted JSON path, a JSON, array or
  binary field has no link. A secret field never sorts, because the order would tell
  something about its value. Any other name in `?sort=` is ignored.
- A foreign key sorts by the name you see. If the target has a `view` hook, it sorts
  by the stored key.
- Empty values come last when ascending and first when descending, on every database.
- A field with choices sorts by the stored value, not by its label.
- Sorting a big table needs an index on that column, or the database sorts every row.
- A `view` hook that finds more rows than `Builder::view_hook_scan_cap` switches sorting
  off: the headers have no links and `?sort=` is ignored. The gaps on a sorted page would
  hint at the hidden rows. Narrow the list with search or filters to sort again.

**Pagination.** `list_per_page` sets the page size; navigate with `?page=N`.
A page past row 100 000 (list and audit log) answers 400; narrow it with search or filters.
Totals are bounded: a list counts at most `count_cap` rows (default 10 000,
`Builder::count_cap(n)`). Past it the header shows "10,000+ rows", the pager has
no last page, and facets list values without counts (bools and choices from the
schema, FK values from the target table).
For very large tables, register them with `Builder::skip_count_for([...])` to
skip the `SELECT COUNT(*)` (the pager then shows "Page N" without a grand
total); a per-request `?count=skip` does the same ad hoc. Such a table also
skips the `list_filter` facets and the date-hierarchy buckets (only the
breadcrumb stays), since each is a full scan.

**Search.** When `search_fields` is set, a search box appears and matches those
fields with `ILIKE` (PostgreSQL) / `LIKE` (MySQL, SQLite). `search_help_text`
renders as its caption.

**Date hierarchy.** With `date_hierarchy` set, a year → month → day breadcrumb
sits above the table; drilling in adds half-open range filters on that column
using tri-dialect date extraction (PostgreSQL `EXTRACT`, MySQL, SQLite `strftime`).

---

## The change form

`GET /<prefix>/<table>/new` (create) and `GET /<prefix>/<table>/<pk>/edit`
(edit) render the form. `fieldsets` groups the inputs into titled sections;
without it, all editable fields appear in one block.

A create form that leaves out a required column (not null, no default) could
never save, so building the admin panics and names the model and column. A
`read_only` table is exempt.

[![The Post change form grouped into Content and Publishing fieldsets, each field with the right input widget for its type](img/admin-fieldsets.png)](img/admin-fieldsets.png)

Submitting a form validates the input, writes the row and records an audit entry.
**Save** then goes to the list, **Save and continue editing** opens the form again, and
**Save and add another** opens an empty one. A user who may not change the row lands on
its detail page instead, and one who may not add rows does not see the last button.

The read-only **detail** view (`GET /<prefix>/<table>/<pk>`) shows every field plus
inlines and the audit card (below). Its **Edit** and **Delete** buttons lead to
the form and the delete confirmation.

### Form widgets

Each field renders an input matching its type by default — `<input type="number">`
for integers, `type="date"`/`datetime-local` for dates, `type="checkbox"` for
bools, one line for a string with a `max_length` up to 255, a `<textarea>` for a longer one,
and so on. An FK column is a `<select>` of the target's rows (see below).
A `choices` or `text_enum` field is a `<select>` of its values; any other posted
value is refused with a form error.
A refused value is explained in plain words with the field's label ("Rating must be a whole number."),
above the form and under its input. The input is marked too, in inline rows as well.
So is a value another row already has ("A Post with this Slug already exists."): with a key of
several fields, each of them is marked. A refused form never sends a typed password back; it
asks you to type it again.

Override per field with `formfield_overrides = "field:widget"`:

| Widget | Applies to | Renders |
|---|---|---|
| `text` | String | one-line text input, also when `max_length` is over 255 |
| `textarea` | String | multi-line `<textarea>` |
| `password` | String | `<input type="password">` |
| `email` | String | `<input type="email">` |
| `url` | String | `<input type="url">` |
| `tel` | String | `<input type="tel">` |
| `search` | String | `<input type="search">` |
| `color` | String | `<input type="color">` |
| `range` | integers | `<input type="range">`, a slider from `min` to `max` |
| `hidden` | any | `<input type="hidden">` |

**A colour or slider with no value.** A browser cannot show an empty colour or slider: it
sends black, or the middle of the slider. So a nullable field with the `color` or `range`
widget gets a "No value" box beside it. While the box is ticked, the field is saved as empty.
Picking a value unticks it. Tick it again to clear the field. A script that posts the form
ticks it with `empty-<field>=1`.

**A stored value the widget cannot show.** The colour picker knows only `#rrggbb`, and a slider
stops at its ends. When the field holds `red`, or 500 on a slider up to 100, a ticked "Keep red" box
stands beside it, and a save leaves the value alone. Picking a new value unticks it. A script that
posts the form ticks it with `keep-<field>=1`.

**Line breaks.** A one-line input drops them, so stored text that has some is shown in a
`<textarea>`. Browsers send every line break as CRLF. The admin saves new and edited
text with LF. Text that differs from the stored one only in its line breaks was not
edited, so it stays as it is stored.

### Editing foreign keys

A foreign key is a `<select>` with the names of the target's rows, in inline rows too.
You write nothing for it. The name is the target's `display` field.

- **Which rows.** Only rows this user may see: the target's queryset hooks, its `view`
  hook and soft deletes apply. Without the `view` permission on the target the field
  is a plain input for the key, with no names.
- **Big tables.** With more than 100 rows the field becomes a search input, the same as
  `autocomplete_fields`. Give the target a `search_fields`, or typing finds nothing.
  Type a name and pick a row; the field then holds its key. A table in
  `Builder::skip_count_for` always gets the search input.
  An inline panel with very many rows does the same earlier, to keep the page small.
- **A row that is not in the list.** The record may point at a row that is now deleted
  or hidden. Its key stays selected, without a name, and a save keeps it. You cannot
  pick such a row anew: the server refuses it.
- **Empty.** A nullable field can be set to empty. A required one starts empty on a new
  form, so nobody saves the first row by accident.
- **Same names.** Rows with the same name show their key too: `Alan Turing (3)`. A
  secret field is never used as a name; the primary key is.

The form reads each target table once, however many fields and inline rows point at it.
It reads 101 rows at most and does not count.

To choose another way, name the field in the `admin(...)` block:

- **`raw_id_fields`** — a plain id input plus a lookup link to the target's list.
- **`autocomplete_fields`** — always the search input. It fetches suggestions from the
  target model's `search_fields` via `GET /<prefix>/<target>/__autocomplete?q=…`.
- **`formfield_overrides`** — any widget from the table above.

Many-to-many fields are not editable in the admin. The form has no input for an
`m2m(...)` relation, so a save leaves its junction rows as they are. Change them in
code with the relation's accessor, for example `product.tags_m2m().set(...)`.

### Prepopulated & read-only fields

`prepopulated_fields = "slug:title"` emits client-side JS that slugifies the
source field into the target as you type (combine multiple sources with
`+`, e.g. `"slug:section+title"`). It follows the rule of `rustango::text::slugify`. `readonly_fields` renders the named fields as
escaped text on the form instead of inputs.

---

## Inlines

Inlines show a child model's rows on the parent's page. Register one at module
scope:

```rust
rustango::register_admin_inline!(
    parent = "posts",
    child  = "comments",
    fk     = "post_id",                                     // child column → parent PK
    kind   = rustango::admin::inlines::InlineKind::Tabular, // or Stacked
    label  = "Comments",
    fields = &["author_name", "body", "created_at"],
);
```

On the parent's **detail** page the children render as a read-only table; on the
**edit** page they become an editable FormSet (add / change / delete rows in
place). Options: `kind` (`Tabular` — one table row per child, or `Stacked` — a
fieldset per child), `label`, `fields` (default: every scalar except the FK),
`extra` (blank rows offered for adding), `max_num` (the most rows one parent may
have: no more blank rows are offered, and a save past it is refused), and `readonly_fields`. A user without the child's `add` permission gets no
blank rows, and one without `delete` no Delete boxes. Inline rows pass the child's `view` hook,
secret fields are never shown, and an extra row with a typed natural PK inserts.
A row is saved as on the child's own page: a typed password is checked and hashed.

**Two people at once.** Only the fields you changed are saved, on the edit form and in each
existing inline row. Say you fix a typo in a product's text while a shop sells three pieces:
your save writes the text, and the new stock stays. If you both changed the same field, the
last save wins. A save with no change writes nothing: no audit entry, no signal and no hook
call. An inline row your colleague deleted meanwhile stops your save with a message.

The page carries a digest of each shown value for this (`shown-<field>`, in a row
`<prefix>-<n>-shown-<field>`, never for a secret). A script that posts the form without it
writes every field it sends. A hook of `AdminDerivedField` gets the changed fields in `values`;
read the others from `before`. The operator console's tenant form and shared single sign-on
form work the same way.

[![A post's detail page: read-only fields, the Comments inline table, and the audit-trail card showing the create entry as a JSON diff](img/admin-detail.png)](img/admin-detail.png)

For child rows attached by a generic foreign key (content-type + object-pk pair)
rather than a single FK column, use `register_admin_inline_generic!(parent, child,
ct = "content_type_id", pk = "object_pk", …)` — same options otherwise.

---

## Bulk actions

Name the actions in `admin(actions = "...")`, then register a handler per action
on the `Builder`. The handler receives an `ActionCtx`: the admin's write
transaction, the primary keys of the selected rows that passed the permission
checks, the user those checks ran for, and (under tenancy) the tenant:

```rust
use rustango::admin::{ActionPerm, AdminError};
use rustango::core::SqlValue;

let admin_router = admin::Builder::new(pool)
    .register_action("posts", "publish", ActionPerm::Change, |mut ctx| {
        Box::pin(async move {
            let query = Post::objects()
                .filter("id__in", SqlValue::List(ctx.pks().to_vec()))
                .update()
                .set("status", "published")
                .compile()
                .map_err(|e| AdminError::Internal(e.to_string()))?;
            rustango::sql::update_tx(&query, ctx.tx()).await?;
            Ok(())
        })
    })
    .register_action("posts", "archive", ActionPerm::Change, /* … */)
    .build();
```

Pick rows with the checkboxes, choose the action in the picker, and submit
(`POST /<prefix>/<table>/__action`). `delete_selected` is built in — you don't
register it. An action name listed in `admin(actions = ...)` without a
registered handler simply won't appear.

`delete_selected` first shows a page that says how many rows will go, and
deletes them when you confirm. It is a plain form, so it works without
JavaScript. A script that posts the action itself is not asked. After any
action you are back on the same list: same filters, search, order and page.

`ActionPerm::Change` checks the action like an edit: `{table}.change` plus an
object hook named after the action. An action that deletes should pass
`ActionPerm::Delete`, so it needs `{table}.delete` and runs the `delete` hook
instead. It still needs `{table}.change`, and it is audited and signalled as an
edit.

The handler writes through `ctx.tx()`, so its writes and their audit rows commit
or roll back together. Write only through that transaction: a second connection
can deadlock a single-connection SQLite pool. `ctx.actor()` is who ran the
action, and `ctx.method()`, `ctx.path()` and `ctx.client_ip()` describe the
request; the raw request (cookies included) is behind
`ctx.raw_request_parts_with_credentials()`, so keep it out of logs.

---

## Audit trail

Add `audit(track = "field1, field2")` to a model and every create, update and
delete is recorded to the `rustango_audit_log` table (created for you when you
run `migrate`). `track` selects which fields are captured in the diff (omit it
to track all scalars). Admin writes, inline rows included, are logged for every
model: for an `audit(...)` model in the write's transaction, so a failed entry
undoes the write; for any other model best-effort, after the commit.

```rust
#[rustango(table = "posts", audit(track = "title, body, status"))]
```

Each entry stores the table, primary key, operation, source, a per-field diff
(`{before, after}`) as JSON, the actor, a timestamp, and a tamper-evident
fingerprint. Two places surface it:

- The model's **detail page** grows an **Audit trail** card listing recent
  changes (who, when, and what), with a **View full history** link
  (shown in the [detail screenshot](#inlines) above).
- A row's entries are filed under its key's canonical text, so `/posts/007`
  and `/posts/7` share one history.
- The sidebar's **Activity** view (`GET /<prefix>/__audit`) is a cross-row feed,
  newest first, with facet cards for entity / operation / source and a cleanup
  form to purge entries older than N days (itself recorded as an audit entry).
  Each facet card shows up to 15 values plus the active one; "+N more"
  (`?facet_show_all=<col>`) lists at most 200, so filter the feed to reach the rest.
  Under `with_user_perms`, tables with a queryset or `view` hook show here
  only to superusers.

Both show one line per field: `price: 10 → 12` for a change, `price: 10` for a
create or a delete. `none` in italics is a null and `empty` is an empty text. A
value is cut after 80 characters and an entry lists 20 fields; **Full JSON**
opens the whole entry. JSON and array fields are logged as JSON. A secret, or a
field shown with the `password` widget, reads `[set]` or `[changed]`, never its value.

[![The Activity feed: every audited change across models with JSON diffs, facet cards by table/operation/source, and a cleanup form](img/admin-audit.png)](img/admin-audit.png)

---

## Computed columns and custom filters

When the declarative block isn't enough, two module-scope macros extend the list
view:

**Computed columns** — a derived, non-database column:

```rust
rustango::register_admin_computed!(
    "posts", "word_count", "Words",
    |row| row.get("body").and_then(|v| v.as_str())
             .unwrap_or_default().split_whitespace().count().to_string(),
);
// then add `word_count` to admin(list_display = "...").
```

The closure receives the row as `serde_json::Value` and returns pre-escaped
HTML. A 5-argument form adds `link = |row| Option<String>` to wrap the cell in
an `<a>`.

**Custom list filters** — filter logic the auto-facets can't express:

```rust
fn by_status(value: &str) -> Vec<rustango::core::Filter> { /* map value → predicates */ }

rustango::register_admin_list_filter!(
    "posts", "status", "Status",
    &[("draft", "Drafts"), ("published", "Published")],   // (value, label) choices
    by_status,                                            // fn(&str) -> Vec<Filter>
);
```

---

## Custom views, querysets and permissions

Three more registration macros hook into a model's admin pages:

- **Custom admin pages** —
  `register_admin_view!("posts", "duplicate", Method::POST, "Duplicate", handler)`
  mounts an extra page/action at `/<prefix>/posts/duplicate`. The handler is an
  async `fn(Pool, Request) -> Response`. (Reserved suffixes like `new`,
  `__action`, `__autocomplete`, `{pk}`, `{pk}/edit`, `{pk}/delete` are skipped
  with a warning.) Under `with_user_perms` a GET needs `{table}.view` and a
  POST/PUT/PATCH/DELETE `{table}.change`; add `perm = "publish"` to require `{table}.publish`.
  [Below](#a-custom-page-inside-the-admin-frame): render it inside the admin's frame.
- **Queryset scoping** —
  `register_queryset_scope!("posts", hook)` where `hook: fn(&Parts) -> Vec<Filter>`
  narrows what a request can see (e.g. only the current user's rows). Multiple
  hooks on a table compose. A create, edit or inline row that points an FK at a
  target row its hooks, soft delete or `view` hook hide is refused with "no such object".
- **Row-level permissions** —
  `register_object_permission!("posts", "change", check)` where
  `check: fn(&Parts, Option<&Value>) -> bool` allows or denies per row. Built-in
  handlers consult the `add`, `change`, `delete` and `view` actions; multiple
  hooks AND together. A row the `view` hook hides is a 404 on its item pages.
  A create, edit or inline row whose saved row the `view` hook would hide is a
  403 that writes nothing. Edits, deletes and bulk actions judge the row locked
  in the write's transaction.
  ViewSets run the same hooks and scopes (see [viewsets.md](viewsets.md)). A `view` hook also hides rows from the list, autocomplete,
  FK facet names and FK cell names. The list runs it over every row its filters
  and search match, so totals, facets, date buckets and search leave hidden rows
  out; past 10 000 rows (`Builder::view_hook_scan_cap`) it withholds them instead.
  A queryset hook does this in SQL and scales.
- **Secret fields** — a field with the `password` widget
  (`formfield_overrides = "x: password"`) never shows its value and is never
  searched, filtered or faceted. Nothing else marks a secret: give `token` / `api_key` fields that
  widget too. A foreign key that stores such a secret shows as `set` too, in lists,
  detail pages, inlines and filters. Links and edit forms still carry the value.

For coarser, codename-based access control, `Builder::with_user_perms([...])`
gates each table on `{table}.view` / `.add` / `.change` / `.delete`: missing
`view` hides the model; a signed-in user's direct hit gets a 403 naming
`{table}.view` (as in the tenant admin), without a login a 404; missing `change` renders it
read-only, and missing `add` / `delete` removes those buttons.

### A custom page inside the admin frame

A custom view can answer with any response. To make its page look like the rest
of the admin (sidebar, brand, messages), ask the request for its `AdminViewCtx`
and let it render the page:

```rust
use axum::response::{IntoResponse, Response};
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use rustango::admin::{AdminHtml, AdminPage, AdminViewCtx};
use rustango::sql::Pool;

async fn stats(_pool: Pool, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return StatusCode::FORBIDDEN.into_response(); // not an admin request
    };
    let mut body = AdminHtml::text("42 posts, 3 drafts");
    if ctx.holds("posts", "publish") {
        body = body
            .push(AdminHtml::trusted(r#"<form method="post" action=""#))
            .push(AdminHtml::text(&ctx.url("/posts/publish-all")))
            .push(AdminHtml::trusted(r#"">"#))
            .push(ctx.csrf_input())
            .push(AdminHtml::trusted(
                "<button>Publish the drafts</button></form>",
            ));
    }
    ctx.render(AdminPage::new("Post statistics", body))
}

rustango::register_admin_view!("posts", "stats", Method::GET, "Statistics", stats);
```

- **Who gets in** does not change: the admin checks the login and the view's
  codename first. Only then does the request carry an `AdminViewCtx`, so
  anywhere else `from_extensions` gives `None`.
- **`holds(table, codename)`** asks the admin's own permission check. A
  superuser holds everything, and a personal deny beats a role's grant. It is
  `false` for a table this admin does not show, and for `add`, `change` and
  `delete` on a read-only table. Check it again in the view that does the work:
  hiding a button stops nobody from posting to it.
- **`AdminHtml`** has two ways in. `text` escapes, so use it for every value
  from a user or the database. `trusted` writes markup as it is, so use it only
  for markup you wrote, or for a template that escapes its values.
- **`csrf_input()`** goes in every form that posts to the admin. An inline
  `<script>` or `<style>` needs `nonce="{csp_nonce()}"` under a strict content
  security policy.
- `AdminPage` also takes `with_subtitle`, `with_crumbs` (links to parent pages,
  as `AdminCrumb::new(label, url)`) and `with_status`, such as 422 for a form
  shown again with its errors.
- **Only your pages.** With `#[rustango(access = "own_pages")]` on the model, the
  admin has no list, form, delete or bulk action for the table, for superusers
  too. Your views may then use their paths: `""` is the page the sidebar links
  to, `"new"` the Add link, `"{id}"` one row. The codenames work as before.
- **`read_only(table)`** says whether the admin is read-only there for everyone.
  Ask it before a write that needs a codename of your own, such as `publish`.
- **`reads_audit()`** says whether the user may read the audit log for your
  table. Ask it before you show a link to the history.
- **`is_tenant_admin()`** (feature `tenancy`) says whether this is one tenant's
  admin. Pass the context to `TenantJobs::on(&ctx)` to queue a job for that tenant.

---

### Tables made at run time

Your customers may make tables that your code does not know: see
[runtime models](runtime-models.md#pages-in-the-admin). With the add-on crate
`rustango-dynmodels` and its feature `console`, the admin shows the rows of such
a table in its normal pages: the list, the form, delete, bulk delete and the
audit log. Without the add-on, nothing changes.

- **Rights.** A table `ud_parts` needs `ud_parts.view`, `ud_parts.add`,
  `ud_parts.change` and `ud_parts.delete`, like any model. Without
  `ud_parts.view` the page is a 404, as if there were no such table.
- **Sidebar.** The group "Data" has the page **Warehouse** and up to 50 tables that this
  person may view. With more, a last line leads to the page **Warehouse**, which lists them all.
  The home page shows the same tables as tiles.
- **Links.** The form shows the rows of the linked table by name. If this person may not view
  that table, the field is closed and says why.
- **Cost.** Each admin page reads the names of the tables once. Without the console it reads nothing.
- **`show_only` hides them.** The admin then serves only the tables you name. Name
  each runtime table too, or do not use `show_only`.
- **Staff.** With `admin-staff`, the permission forms list the codenames of these tables, and
  `create-admin-role --perm ud_parts.view` takes them.

---

## Authentication

By default the admin is **open** — anyone who can reach it can use it. Gate it in
one of two ways:

- **Session auth (built in).** `Builder::with_session_auth(secret)` mounts
  `/login` + `/logout` (and an optional `/account/password` change page) and
  wraps every other route in middleware that redirects anonymous requests to the
  login form. Credentials live in the `rustango_admin_users` table
  (`username`, argon2 `password_hash`, `is_superuser`, `active`, `created_at`);
  changing a password revokes that user's other sessions. Optional TOTP
  two-factor is available behind the `totp` feature, with enrollment under
  `/account/totp`; enrolling also ends the user's other sessions.

  ```rust
  let admin = admin::Builder::new(pool)
      .with_session_auth(session_secret)
      .secure_cookies(true)              // HTTPS-only cookie in production
      .build();
  ```

- **Front it with your own auth.** Leave the admin open and put HTTP Basic auth,
  OAuth2, or corporate SSO in front of the nest path with your own middleware.
  The admin mounts CSRF only with session auth, and Basic auth is re-sent by the
  browser on its own, so a Basic-auth admin's mutations are cross-site forgeable;
  see [Security → CSRF](security.md#protecting-against-csrf).
  [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication) shows how such a
  middleware is built, with Bearer tokens for an API.

When session auth is on, the sidebar footer shows a **"Signed in as _username_"**
line and a **Logout** button (a `POST` form). Standalone admins post to
`{admin_prefix}/logout` by default; a tenant admin sits behind the tenancy
layer's own logout route, so point the button there with `Builder::logout_url`.
Logout stamps the user's `sessions_revoked_at`, so it ends their sessions on every device:

```rust
let admin = admin::Builder::new(pool)
    .with_session_auth(session_secret)
    .logout_url("/staff-logout")       // POST target for the sidebar Logout button
    .build();
```

The tenant-admin builder wires this to its `RouteConfig::logout_url`
automatically, so the button always hits a route that exists.

The admin refuses an edit that unchecks **active** on the signed-in user's own
row, as the operator console does: ask another admin.

Unchecking **active** in the admin stamps `sessions_revoked_at` too. A direct
ORM write to `active` does not; in your own code use
`rustango::auth::signed_cookie::deactivate::<AdminUser>(&pool, id)` (or `Operator`, `User`),
so a later reactivation revives no old cookie.

---

## Staff access

By default only superusers can sign in to an admin built with
`with_session_auth`. Turn on the `admin-staff` feature to let other admin
users in, each limited to what their roles grant. It adds four tables
(`rustango_admin_roles`, `rustango_admin_role_permissions`,
`rustango_admin_user_roles`, `rustango_admin_user_permissions`) through the
system app `rustango_admin_staff`; run `migrate` after you turn it on. It
needs no tenancy.

Pick who may enter with `Builder::console_access(rule)`:

| Rule | Who signs in |
|---|---|
| `ConsoleAccess::SuperusersOnly` | Superusers only (the default). |
| `ConsoleAccess::AccessAdmin` | Superusers and users who hold `auth.access_admin`. |
| `ConsoleAccess::AnyActiveUser` | Every active admin user. Refused at `build()` on the prod tier. |

A refused user gets no cookie: the login form names what is missing.
`console_access` and `with_user_perms` both set how the admin checks access;
the later call wins.

What a staff user sees:

- A model shows up when they hold `{table}.view`. A direct hit on a hidden
  model gets a 403 naming the codename. Add, change and delete need
  `{table}.add` / `.change` / `.delete`; a refused write is a 403 naming
  `{table}.{action}`.
- A user with nothing shared sees "No models are shared with you yet".
- A denial (`granted = false` on a user permission) beats every role.
- Changes apply on the next request; no sign-out is needed.
- Admin-only tables (admin users, SSO setup, the grant tables of other
  features) stay superuser-only, whatever a role grants. List the ones staff
  may reach with `Builder::staff_tables([...])`. The staff grant tables
  themselves are reachable by codename, so you can delegate role management.
- A staff user can't grant more than they hold, can't change their own
  grants, and can't rename or delete a managed role. Codenames the admin
  doesn't know are refused; the permission forms offer a picker of the known ones.

- The [Jobs page](jobs.md#the-jobs-page-in-the-admin) shows with
  `rustango_jobs.view`, with its [run history](jobs.md#run-history-when-did-it-run-and-how-long);
  `rustango_jobs.manage` adds retry and cancel. Staff can't
  hold `rustango_jobs.view_payload` or `rustango_jobs.delete`.

The migration seeds a managed `staff` role that holds `auth.access_admin`.
Run `migrate` first: the role verbs make missing tables, but only the migration seeds `staff`. Then manage roles from the command line:

```bash
cargo run -- create-admin-role editors --perm auth.access_admin --perm post.view --perm post.change
cargo run -- create-admin alice --role editors
cargo run -- grant-admin-role bob editors
cargo run -- list-admin-roles --user bob
```

The verbs are in [manage](manage.md). Roles can also be edited in the admin
itself.

In code, call `admin::Builder::new(pool).with_session_auth(secret).console_access(ConsoleAccess::AccessAdmin).staff_tables(["invoice"])` before `build()` (`ConsoleAccess` is in `rustango::admin::access`; `invoice` stands for an app model with `access = "admin_only"`).

**Errors.** A table the user may not view or write answers 403 with
`AdminError::MissingPermission { table, action }`. A grant a staff user may
not make is refused with `GrantRefusal` (`NotHeld`, `OwnGrants`,
`UnknownCodename`, `Managed`, …), shown on the form. `ConsoleAccess::AnyActiveUser`
with session auth panics at `build()` on the prod tier.

**Tenancy.** `admin-staff` is for the bare admin and its `rustango_admin_users`.
The tenant admin uses each tenant's own roles and grants
([Permissions](auth-backends.md#permissions-require_perm)); `console_access` there takes the
same `ConsoleAccess` values.

**Backends.** The four tables and the checks are the same on PostgreSQL,
MySQL and SQLite. Codenames compare exactly, so `Post.view` is not
`post.view`.

---

## Theming and branding

| Method | Effect |
|---|---|
| `.theme_mode("light" \| "dark" \| "auto")` | Default colour theme (sets `data-theme` on `<html>`). |
| `.title(s)` / `.subtitle(s)` | Sidebar header text. |
| `.brand_logo_url(url)` | Logo rendered above the title. |
| `.brand_name(s)` / `.brand_tagline(s)` | Per-tenant overrides of title/subtitle. |
| `.primary_color("#2c6fb0")` | Brand colour: buttons, links and the active nav item. Text on it turns dark when white would be hard to read. |
| `.tenant_brand_css(css)` | A pre-built `:root{…}` CSS-variable block, inlined for per-tenant palettes. |
| `.from_settings(pool, &settings)` | Build branding + visibility from your config file's `[admin]` / `[brand]` sections; see below. |

### Config: `[admin]` and `[brand]`

`Builder::from_settings(pool, &settings)` reads `[admin]` from
`config/default.toml` or `config/<env>_settings.toml`, and falls back to
`[brand]` for the chrome. A scaffolded project's `urls.rs` already calls it.
`Builder` calls made after it still win.

```toml
[admin]
title            = "Acme Admin"
subtitle         = "Back office"
logo_url         = "/static/acme-logo.png"
theme_mode       = "auto"           # auto | light | dark
url_prefix       = "/admin"
allowed_tables   = []               # empty = every registered model
read_only_tables = ["orders"]
session_timeout_minutes = 30        # sign out after 30 quiet minutes
docs_link        = "/handbook"      # false = no link
```

| Key | Default | Falls back to | What it does |
|---|---|---|---|
| `title` | `Rustango Admin` | `[brand] name` | Sidebar heading and the page `<title>` |
| `subtitle` | none | `[brand] tagline` | Line under the heading |
| `logo_url` | none: no logo | `[brand] logo_url` | Image next to the heading |
| `theme_mode` | `auto` | `[brand] theme_mode` | Starting theme, the `data-theme` on `<html>` |
| `url_prefix` | `/__admin` | `[routes] admin_url` | Prefix of every admin link. Nest the router at the same path: `Builder::settings_prefix(&settings)` returns it, and the scaffold falls back to `/admin` |
| `allowed_tables` | `[]`, every model | | Same as `show_only` |
| `read_only_tables` | `[]` | | Same as `read_only` |
| `require_access_admin` | `true` | | Tenant admin only: `true` is `ConsoleAccess::AccessAdmin` (a non-superuser needs `auth.access_admin`, else a 403), `false` is `AnyActiveUser` (every active user, limited to their table permissions) |
| `session_timeout_minutes` | none: no limit | | Sign a user out after this many minutes without a request; see [Idle sign-out](#idle-sign-out). `0` is no limit |
| `docs_link` | the rustango docs of your version | | The **Docs** link in the sidebar. A URL points it at your own handbook: an `http://` or `https://` address, or a path on this site. `false` hides it |

The **Docs** link opens in a new tab. Only signed-in users see it, because its
address names your rustango version. An admin without a login never shows it.
The server itself never opens the address.

A tenancy app (`Cli::tenancy()`) applies `title`, `subtitle`, `url_prefix`,
`allowed_tables`, `read_only_tables`, `session_timeout_minutes` and `docs_link`
to the tenant admin too.
`docs_link` also goes to the operator console.

`[brand]` also styles the built-in error pages, which a page load in a browser gets; see [Error pages](html-views.md#error-pages).

`[brand] primary_color` tints this admin, the operator console and the error
pages. Through `Cli` and
`Builder::from_settings` the session cookie is `Secure` unless
`[security] secure_cookies = false`. A bare `Builder::new` is `Secure` too,
unless `RUSTANGO_ENV` is `dev` or `test`. For local work without HTTPS see
[Secure cookies](security.md#secure-cookies).

The scaffold's `config/dev_settings.toml` sets `[brand] tagline = "dev"`,
which shows here as the subtitle; see
[the tier taglines](operator-console.md#the-dev-and-staging-taglines).

**Your own logo.** `logo_url` goes into `<img src>` as is. Serve the file
from your app: put it at `assets/acme-logo.png`, add
`.with_static("/static", "./assets")` to your `Cli::new()` chain in `main.rs`,
and set `logo_url = "/static/acme-logo.png"`. The admin and the static mount
share a host, so a path works. A full URL to a CDN works too.
`[brand] logo_path` is for the operator console only; this admin ignores it.

### Colours, fonts and the theme

All built-in pages share one theme: the admin, the tenant login, the operator
console, the error pages, the welcome page and the debug pages. It is two files
in `styles/`:

- `tokens.css` holds every design token as a CSS custom property: colours
  (`--rg-bg`, `--rg-fg`, `--rg-primary`, …, light and dark side by side through
  `light-dark()`), fonts (`--rg-font-body`, `--rg-font-head`, `--rg-font-mono`),
  type sizes (`--rg-fs-xs` … `--rg-fs-2xl`), spacing (`--rg-s1` … `--rg-s7`),
  radius (`--rg-r1` … `--rg-r4`), shadows (`--rg-shadow-1` … `-3`) and stacking
  (`--rg-z-*`).
- `theme.css` holds the component rules and reads only those tokens.

No other template or Rust string holds a `<style>` block, a `style="…"`
attribute or a colour; a test fails if one does.

**Your own theme.** Point `[theme] css` at a stylesheet, or call
`Builder::theme_css(css)`, or `rustango::theme::set_css(css)` in code. It loads
after the built-in theme on every page, so overriding a token restyles them all:

```toml
[theme]
css = "static/theme.css"
```

```css
/* static/theme.css */
:root {
  --rg-brand: #0f766e;
  --rg-r2: 2px;
  --rg-font-body: "Inter", system-ui, sans-serif;
}
```

The file is read once at boot and served as `theme-override.css?v=<hash>` next
to `theme.css`; pages that inline the theme (error pages, welcome) inline it
too. A file that contains `</style` is refused. `[brand] primary_color` stays as
the shortcut for `--rg-brand`; the hover, soft and dark shades derive from it.
Template block overrides still work on top.

The theme follows the system (`auto`) until the user picks light or dark with
the button in the top bar; the choice is kept in `localStorage`. The tokens need
a browser from 2024 or later (`light-dark()`, relative colours).

`theme.css` is served under the static URL (`/__static__` by default) with its
fonts: Instrument Sans, Red Hat Text and Spline Sans Mono, latin subset,
self-hosted under the SIL Open Font License (`fonts/OFL.txt` sits next to
them). Nothing loads from a CDN. Every font stack falls back to the system
fonts. Links carry `?v=<hash>`, so the files are cached for a year and a new
build gets new URLs. If you point `static_url` at another host, serve
`theme.css`, `theme-override.css` and `fonts/` from there too.

**Strict CSP.** The stylesheets and fonts are same-origin, so
`default-src 'self'` covers them. The brand colour is an inline `<style>` and
the scripts inline `<script>` tags, each with the request's nonce. No page uses
a `style="…"` attribute or an inline event handler.

After a create, save, delete or bulk action the next page shows a short
confirmation that hides itself after five seconds. The redirect carries a fixed
code (`?_notice=saved`), never text, so a crafted link can only show one of
the stock messages.

The sign-in page lists facts read from this server's configuration: sign-in
methods, two-factor, the session cookie flags and the audit log. It never shows
the version; the home page does, after sign-in.

### The tenant admin

In a tenancy project each tenant's admin is served on that tenant's host at
`/admin` (`RouteConfig::admin_url`; the bare `Builder` default `/__admin` does
not apply). Old `/__admin` links still reach it, unless
`RouteConfig::legacy()` makes `/__admin` the main path.

A hand-built `TenantAdminBuilder` must choose its auth before `build()`:
`.with_session(secret)` for the tenant login, or `.without_auth("reason")` for
a demo or trusted intranet, where any visitor can read and write the tenant.
Without either, `build()` does not compile; the reason is logged at boot.
`server::Builder` and `Cli` add the session for you.

With a session, `.console_access(ConsoleAccess::..)` decides who enters:
`AccessAdmin` (default: superusers and holders of `auth.access_admin`, directly
or through a role), `SuperusersOnly` or `AnyActiveUser` (limited to table
permissions; also `[admin] require_access_admin = false`). Others get a 403. A
password or SSO sign-in that lands on the admin is refused at once, with no
session; one that lands on an app page (`next` or a landing rule) keeps its
session for `SessionUser`, and the admin still answers 403.
In the roles, role permissions, user roles and user permissions tables a
non-superuser grants or revokes only codenames they hold, assigns only roles
whose codenames they all hold, and never changes their own roles or grants.
Deleting or renaming a role counts as revoking all its codenames. A role marked
managed (made by `create_role`, `get_or_create_role` or `create-role`) is the one
seeds and SSO role maps find by name, so only a superuser may create one here,
rename or delete it, or change `managed`. Each such
change leaves an audit row.
The codename box of a role permission or a user permission suggests names while
you type: those of the tables this admin serves. A non-superuser sees only
codenames they hold, on tables they can see. You can still type any other name,
for example `reports.export` that your own code checks.

While an operator impersonates, no user row is signed in: `AdminSession.user_id` is
`None` (an `Option<i64>`), and `TenantSessionPayload::user_id()` is `None`. The
admin's change-password and TOTP pages refuse an impersonating operator.

The tenant admin takes its name from the tenant's `Org` row `brand_name`, else
`[admin] title`, else `[brand] name`, else the tenant's display name; the
sidebar, the page `<title>` and the heading all show it. The rest comes from
the `Org` row: the logo is the one uploaded on the console's edit page, else the
framework logo (`rustango.png` under the static URL); the theme is
`theme_mode` and the accent colour `primary_color`, which links take too. See
[per-tenant branding](operator-console.md#per-tenant-branding).

---

### Idle sign-out

People leave an admin page open and walk away. `session_timeout_minutes`
signs them out: after that many minutes without a request, the next click goes
to the sign-in page. The page says why, and after the sign-in the user is back
where they were. It is off until you set it.

```toml
[admin]
session_timeout_minutes = 30
```

- **What counts as activity:** each request to the admin, also those a script
  sends, such as the search in a foreign key field. A page that is only open
  sends nothing. A form sent after the limit is not saved.
- **The other limit stays.** A session also ends 8 hours after the sign-in in
  this admin, and after `RouteConfig::tenant_session_ttl` (7 days) in the tenant
  admin, however busy the user is.
- **It can end a little early,** up to a tenth: 27 minutes instead of 30. The
  time is in the session cookie, and the cookie is not written on each request.
  There is no table and no extra query.
- **Turning it on signs nobody out.** An older cookie counts as active now.

| Where | What applies |
|---|---|
| This admin | the setting, or `.idle_timeout(Duration)` on the builder |
| Your own pages behind `Builder::protect` | the same limit as this admin, and a visit there counts as activity |
| The tenant admin, with impersonation | the setting, or `RouteConfig::tenant_idle_timeout` |
| The operator console | not this setting: it always ends after 30 quiet minutes |
| Your own pages with `SessionUser` | no limit, and a visit there is no activity for the admin. When the admin ends a quiet session, the user is signed out on these pages too |

## `Builder` reference

Every method on `admin::Builder` (each returns `Self` for chaining unless noted):

| Method | Purpose |
|---|---|
| `new(pool)` | Construct from any pool (PostgreSQL / MySQL / SQLite). Defaults: prefix `/__admin`, dev cookies. |
| `from_settings(pool, &settings)` | Construct from parsed config (`config` feature). |
| `settings_prefix(&settings)` | Associated fn, not a builder step: the mount prefix the settings ask for (`[admin] url_prefix`, else `[routes] admin_url`), or `None`. |
| `title(s)` / `subtitle(s)` | Sidebar header / subheader. |
| `admin_prefix(p)` | URL prefix — **must match the nest path**. Default `/__admin`. |
| `audit_url(u)` | Path of the activity/audit view. Default `/__audit`. |
| `static_url(u)` | Prefix for embedded assets (favicon, logo). Default `/__static__`. The bare admin serves a path prefix under its mount. |
| `change_password_url(u)` | Path of the self-serve password-change page (adds the sidebar link). |
| `show_only([tables])` | Whitelist which tables appear; others 404 and are hidden, [tables made at run time](#tables-made-at-run-time) too. |
| `read_only([tables])` | Render those tables but forbid create/edit/delete. |
| `read_only_all()` | Mark **every** table read-only. |
| `count_cap(n)` | Most rows a list or the audit log counts (default 10 000); above it, "N+ rows". |
| `skip_count_for([tables])` | Skip `COUNT(*)` on huge tables (pager shows "Page N"). |
| `view_hook_scan_cap(rows)` | How many rows the list scans through `view` hooks before it withholds the rest. Default 10 000. |
| `with_user_perms([codenames])` | Gate tables on `{table}.view/add/change/delete`. |
| `console_access(rule)` | (`admin-staff`) Who may sign in: `SuperusersOnly` (default), `AccessAdmin`, `AnyActiveUser`. See [Staff access](#staff-access). |
| `staff_tables([tables])` | (`admin-staff`) Admin-only tables staff may reach by codename. |
| `register_action(table, name, perm, handler)` | Register a bulk-action handler; its `ActionCtx` holds the write transaction (audit rows commit with it), the checked rows and the user. |
| `with_session_auth(secret)` | Require cookie login (`/login` + `/logout`). |
| `logout_url(u)` | POST target for the sidebar Logout button. Default `{admin_prefix}/logout`; tenant admins set it to their tenancy logout route. |
| `secure_cookies(bool)` | Set the `Secure` (HTTPS-only) flag on the session cookie. `new` follows `[security].secure_cookies`, else secure unless `RUSTANGO_ENV` is `dev` or `test`. |
| `theme_mode(m)` | `"light"` / `"dark"` / `"auto"`. |
| `protect(router)` | Not a chain step: returns your own router with this admin's login in front, for superusers only. Needs `with_session_auth`. |
| `idle_timeout(duration)` | Sign a user out after this long without a request; zero is no limit. See [Idle sign-out](#idle-sign-out). |
| `docs_link(link)` | Where the sidebar's **Docs** link goes: `DocsLink::to("/handbook")?`, or `DocsLink::hidden()`. From `rustango::server`. |
| `brand_logo_url(url)` | Logo above the title. |
| `brand_favicon_url(url)` | Favicon URL; unset keeps the bundled icon. |
| `brand_name(s)` / `brand_tagline(s)` | Per-tenant brand overrides. |
| `primary_color(hex)` | Brand colour; sets the `--rg-brand` token. |
| `tenant_brand_css(css)` | Per-tenant CSS-variable block. |
| `impersonated_by(operator_id)` | Render an impersonation banner (operator console). |
| `tenant_mode()` | Hide registry-scoped models (set automatically for tenant admins). |
| `registry_mode()` | Serve a tenancy registry: list `Org`, `Operator` and the other registry-only tables a plain admin hides. |
| `build()` | Finalize and return the `axum::Router`. |

---

## Routes reference

All paths are relative to `admin_prefix`:

| Path | Method | What |
|---|---|---|
| `/` | GET | Home — model index + recent actions. |
| `/<table>` | GET | List view (`?q=`, filters, `?sort=`, `?page=`). |
| `/<table>` | POST | Create-submit. |
| `/<table>/new` | GET | Create form. |
| `/<table>/<pk>` | GET | Detail (read-only) view, with inlines + audit card. |
| `/<table>/<pk>` | POST | Update-submit. |
| `/<table>/<pk>/edit` | GET | Edit form. |
| `/<table>/<pk>/delete` | POST | Delete (after confirmation). A row other rows still point at answers 409: a page for a browser, JSON otherwise. |
| `/<table>/__action` | POST | Run a bulk action on selected PKs. |
| `/<table>/__autocomplete` | GET | FK typeahead JSON (`?q=`). |
| `/__docs` | GET | Model reference. |
| `/__audit` (or `audit_url`) | GET | Activity feed + cleanup. |
| `/__jobs` | GET | Background jobs (feature `jobs-postgres`): `?state=dead` (default), `waiting`, `running` or `history`. See [the Jobs page](jobs.md#the-jobs-page-in-the-admin). |
| `/__jobs/<id>` | GET | One job. |
| `/__jobs/<id>/retry`, `/cancel`, `/delete` | POST | Act on it. |
| `/login`, `/logout` | GET/POST | Session auth (when enabled). |
| `/account/password`, `/account/totp` | GET/POST | Self-serve password change / TOTP enrollment. |
| `/account/totp/disable` | POST | Turn TOTP off with a current code. |

Custom routes registered with `register_admin_view!` mount at
`/<table>/<suffix>`. A GET view with a label gets a button in the top bar:
on the list page when its suffix has no path param, such as `"stats"`; on a
row's page when it is one param and a path, such as `"{id}/history"`. An
empty label adds no button. The button shows only to users the view admits.

With `jobs-postgres`, a model whose table is named `__jobs` makes `build()` panic,
because the Jobs page has that path. Rename the table.

---

## The model reference

Every admin ships a live model reference at
`<prefix>/__docs` — a read-only catalogue of every registered model with its
fields, columns, types, flags (PK, unique, …) and relations. Nothing to
configure; it's generated from your models, so it never drifts from the schema.

[![The model reference: every model's fields with column name, Rust type, flags, and relations — generated from the models](img/admin-model-reference.png)](img/admin-model-reference.png)

---

## Try the example

```bash
cd crates/rustango/examples/admin_demo
export DATABASE_URL=postgres://rustango:rustango@localhost:5432/admin_demo
cargo run -- migrate     # tables + the audit-log table
cargo run                # seeds demo data, serves the admin at /admin
```

In PowerShell:

```powershell
cd crates/rustango/examples/admin_demo
$env:DATABASE_URL = "postgres://rustango:rustango@localhost:5432/admin_demo"
cargo run -- migrate
cargo run
```

Then open <http://localhost:8080/admin> and click into **Posts** to see the
filters, search, date hierarchy, actions, fieldsets, inline comments, audit
trail, and model reference — every screenshot on this page — in one place.


---

## See also

- [The ORM cookbook](orm.md) — the models the admin is generated from (incl. the shared audit trail).
- [HTML views](html-views.md) — the generic class-based views the admin is built on.
- [Auth backends](auth-backends.md) · [Sessions](auth-sessions.md) — securing the admin behind a login.
- [Security guide](security.md) — hardening before you expose it.
