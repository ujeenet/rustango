# Coming from Django: Rustango for Django developers

Rustango is a web framework for Rust with the parts a Django developer looks for: an admin, an ORM, migrations, forms, sign-in and a REST API.

This page maps each Django idea to the Rustango one, with a short example. It is a map, not a tutorial: every part links to the guide that has the full story. To build something first, read [Getting started](getting-started.md).

> **New to a term here?** *handler*, *extractor*, *tenant*, *codename*: see the [glossary](glossary.md).

## Table of contents

- [Project and apps](#project-and-apps)
- [manage.py commands](#managepy-commands)
- [Models and fields](#models-and-fields)
- [Migrations](#migrations)
- [Querysets](#querysets)
- [The admin](#the-admin)
- [Views, URLs and templates](#views-urls-and-templates)
- [Forms](#forms)
- [Django REST framework](#django-rest-framework)
- [Users, permissions and sessions](#users-permissions-and-sessions)
- [Signals](#signals)
- [Middleware](#middleware)
- [Celery tasks and jobs](#celery-tasks-and-jobs)
- [Settings and .env](#settings-and-env)
- [Tests](#tests)
- [Multi-tenancy](#multi-tenancy)
- [What is different or missing](#what-is-different-or-missing)

---

## Project and apps

| Django | Rustango |
|---|---|
| `django-admin startproject shop` | `cargo rustango new shop` ([Scaffolding](scaffolding.md)) |
| `manage.py startapp blog` | `cargo run -- startapp blog` |
| `blog/models.py`, `views.py`, `urls.py`, `tests.py` | `src/blog/models.rs`, `views.rs`, `urls.rs`, `tests.rs` |
| `INSTALLED_APPS` | No list. An app is a Rust module, and its models register themselves |
| `manage.py`, `wsgi.py`, `asgi.py` | One program, built from `src/main.rs` |

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new().api(urls::api()).run().await
}
```

The same program is the web server and the command line. There is no separate server such as gunicorn to install.

## manage.py commands

`cargo run -- <command>` takes the place of `python manage.py <command>`.

| Django | Rustango |
|---|---|
| `runserver` | `runserver`, or no command at all |
| `makemigrations` / `migrate` | `dbmigrate make` / `dbmigrate apply` |
| `showmigrations` | `dbmigrate status` |
| `createsuperuser` | `create-admin <name> --superuser`. With tenants: `create-superuser <tenant> <name>` |
| `changepassword` | `change-password` or `reset-password` |
| `check --deploy` | `check --deploy` |
| `dumpdata`, `loaddata`, `flush`, `dbshell`, `inspectdb` | The same names |
| `clearsessions`, `createcachetable`, `sendtestemail` | The same names |
| `collectstatic` | None. The app serves a folder with `Cli::with_static`, or puts the files [inside the program](files.md#static-assets-hashed-names-sri-and-one-file-images) |
| `test` | `cargo test` |
| `shell` | None yet. Write a test or a small command |
| `BaseCommand` in `management/commands/` | `Cli::command("name", "what it does", handler)` ([Custom subcommands](manage.md#custom-subcommands)) |

There are also generators, such as `make:viewset`, `make:serializer`, `make:form` and `make:job`. All commands are in the [`manage` reference](manage.md).

## Models and fields

A model is a Rust struct with `#[derive(Model)]`. The Django version:

```python
class Post(models.Model):
    title = models.CharField(max_length=200)
    body = models.TextField()
    status = models.CharField(max_length=20, default="draft")
    views = models.BigIntegerField(default=0)
    author = models.ForeignKey(Author, on_delete=models.CASCADE)
    published_at = models.DateTimeField(null=True)
    created_at = models.DateTimeField(auto_now_add=True)

    class Meta:
        ordering = ["-created_at"]

    def __str__(self):
        return self.title
```

The Rustango version:

```rust
use chrono::{DateTime, Utc};
use rustango::prelude::*;
use rustango::sql::ForeignKey;

#[derive(Model, Clone, Debug)]
#[rustango(table = "posts", display = "title", default_order = "-created_at")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: String,
    #[rustango(max_length = 20, default = "'draft'")]
    pub status: String,
    #[rustango(default = "0")]
    pub views: i64,
    #[rustango(on_delete = "cascade")]
    pub author: ForeignKey<Author>,
    pub published_at: Option<DateTime<Utc>>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

| Django | Rustango |
|---|---|
| `CharField(max_length=200)` / `TextField()` | `String` with `max_length = 200` / plain `String` |
| `IntegerField`, `BigIntegerField`, `BooleanField` | `i32`, `i64`, `bool` |
| `DecimalField(max_digits=10, decimal_places=2)` | `rust_decimal::Decimal` with `max_digits = 10, decimal_places = 2` |
| `DateTimeField`, `DateField`, `JSONField`, `UUIDField` | `DateTime<Utc>`, `NaiveDate`, `serde_json::Value`, `Uuid` |
| `null=True` | `Option<T>` |
| `choices=...` | `choices = "draft:Draft, live:Live"`, or a Rust enum with `text_enum` |
| `ForeignKey`, `OneToOneField`, `ManyToManyField` | `ForeignKey<T>`, `o2o = "table"`, `m2m(...)` on the struct |
| `Meta.db_table`, `ordering`, `unique_together`, `indexes` | `table`, `default_order`, `unique_together`, `index(...)` |
| `Meta.managed = False`, `proxy = True` | `managed = false`, `proxy` |
| `__str__` | `display = "title"` names one field |

Four things to know:

- The column of `author: ForeignKey<Author>` is `author`, not `author_id`. Add `column = "author_id"` to keep the Django name.
- `default` is a value for the database, written as SQL. In Rust you fill every field when you build the struct.
- `on_delete` is a rule in the database. Without it the database refuses to delete a row that others point at.
- A model has no hidden `id`. You write the primary key yourself; `Auto` means that the database fills it.

See [Models](models.md).

## Migrations

The idea is the same: change the model, let the framework write the migration, then apply it.

| Django | Rustango |
|---|---|
| `makemigrations` | `dbmigrate make` |
| `migrate` | `dbmigrate apply` |
| `migrate blog 0003` (go back) | `dbmigrate down --to blog:0003_add_slug` |
| `showmigrations` | `dbmigrate status` |
| `sqlmigrate blog 0004` | `dbmigrate sql blog:0004_add_views` |
| `squashmigrations` | `dbmigrate squash <app> <from>..<to>` |
| `makemigrations --check` | `dbmigrate make --check` |
| `makemigrations --merge` | `dbmigrate make --merge` |
| "Did you rename the field?" | A flag: `--rename posts.old:new` or `--no-rename` |
| `RunSQL` | A `raw_sql` or `data_sql` operation in a new file |
| `RunPython` | A [data step](migrations-v2-data-steps.md): a Rust function that changes rows in batches |

What differs:

- The files are JSON, not code.
- By default the server applies pending migrations when it starts. Set `[migrate] boot = "off"` to do it only by hand.
- Drops and renames go to a second file, marked `phase: contract`. You ship it when no old version of the app runs any more.

You may see `makemigrations` and `migrate` in the docs. They belong to the older engine v1, which MariaDB projects still use. See [Migrations (engine v2)](migrations-v2.md).

## Querysets

`Post.objects` is `Post::objects()`. A query runs when you call `fetch`, `first`, `count` or `exists` with the database pool, and `.await` the answer.

```rust
let posts = Post::objects()
    .where_(Post::status.eq("live"))
    .exclude("title__icontains", "test")
    .select_related(Post::author)
    .order_by(Post::created_at.desc())
    .limit(10)
    .fetch(&pool)
    .await?;

for post in &posts {
    let author = post.author.value().unwrap(); // loaded by select_related
    println!("{} by {}", post.title, author.name);
}
```

There are two ways to name a column. `Post::status` is checked by the compiler. `"title__icontains"` is the string form you know, and it is checked when the query runs.

| Django | Rustango |
|---|---|
| `.filter(status="live")` | `.where_(Post::status.eq("live"))` or `.filter("status", "live")` |
| `.filter(author__name="Ada")` | `.filter("author__name", "Ada")` |
| `.exclude(status="draft")` | `.exclude("status", "draft")` |
| `.get(pk=1)` | `Post::find_or_fail(1, &pool)`, or `Post::find(1, &pool)` for an `Option` |
| `.first()`, `.count()`, `.exists()` | `.first(&pool)`, `.count(&pool)`, `.exists(&pool)` |
| `.select_related("author")` | `.select_related(Post::author)` |
| `.prefetch_related("posts")` | `fetch_with_prefetch_related(Author::objects(), "posts", &pool)` |
| `.values("id", "title")` | `.values_dict(&["id", "title"])` |
| `.values_list("id", flat=True)` | `.values_list_flat("id")` |
| `.annotate(n=Count("posts"))` | `.annotate_count("posts")` |
| `.aggregate(Sum("views"))` | `.sum::<i64>(Post::views, &pool)` |
| `bulk_create`, `get_or_create`, `update_or_create` | `bulk_insert`, `get_or_create`, `update_or_create` |
| `transaction.atomic()` | `atomic(&pool, ..)` ([Transactions](transactions.md)) |

`Q` and `F` keep their names:

```rust
use rustango::core::F;
use rustango::query::Q;

// Q objects: | is OR, & is AND, ! is NOT
let hot = Post::objects()
    .where_(Q::eq("status", "live") & (Q::gt("views", 100_i64) | Q::startswith("title", "Rust")))
    .fetch(&pool)
    .await?;

// F: the database adds one, so no view is lost
Post::objects()
    .where_(Post::status.eq("live"))
    .update()
    .set_expr("views", F("views") + 1_i64)
    .execute(&pool)
    .await?;
```

`values` with `annotate` groups rows, as in Django. The answer is a list of maps, not a list of models:

```rust
use rustango::core::aggregates::count_all;

// Post.objects.values("status").annotate(n=Count("id"))
let per_status = Post::objects()
    .values(&["status"])
    .annotate("n", count_all().into())
    .fetch(&pool)
    .await?;

// Author.objects.annotate(Count("posts")): each map also has "posts_count"
let authors = Author::objects().annotate_count("posts").fetch(&pool).await?;
```

What differs:

- **No lazy loading.** `post.author.value()` is `None` until you use `select_related`. To load one author later, make the row `mut` and call `post.author.get(&pool).await?`.
- **`values` is only for groups.** To read some columns, use `values_dict`.
- **`exclude` and empty values.** `.exclude("status", "draft")` also leaves out rows where the column is `NULL`. Django keeps them.
- **Relations by name.** `"posts"` in the examples is a name you give on `Author`: `reverse_has(name = "posts", child = "Post", child_fk_column = "author")`.

See the [ORM cookbook](orm.md).

## The admin

You do not register a model. The admin finds every model, and the options are in the `admin(...)` part of the struct:

```rust
#[derive(Model, Clone, Debug)]
#[rustango(
    table = "articles",
    display = "title",
    admin(
        list_display = "id, title, status",
        list_filter = "status",
        search_fields = "title, body",
        ordering = "-id",
        readonly_fields = "status",
        list_per_page = 25,
    )
)]
pub struct Article {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: String,
    #[rustango(max_length = 20)]
    pub status: String,
}
```

| Django `ModelAdmin` | Rustango |
|---|---|
| `list_display`, `list_filter`, `search_fields`, `ordering` | The same names |
| `fieldsets`, `readonly_fields`, `list_per_page`, `date_hierarchy` | The same names |
| `autocomplete_fields`, `raw_id_fields`, `prepopulated_fields` | The same names |
| A method in `list_display` | `register_admin_computed!` |
| `SimpleListFilter` | `register_admin_list_filter!` |
| `TabularInline`, `StackedInline` | `register_admin_inline!` with `InlineKind::Tabular` or `InlineKind::Stacked` |
| `actions` | `actions = "publish"`, and a function given to `Builder::register_action` |
| `LogEntry` | An [audit trail](admin.md#audit-trail) that also keeps the old and new values |
| Not registered | `access = "own_pages"` or `access = "never"` on the model |

A new project from the default template puts the admin behind a login. If you mount it by hand, call `with_session_auth` on the `Builder`: without it, everyone can open the admin. In an app with one database only superusers can sign in, until you turn on the `admin-staff` feature. See [The admin](admin.md).

## Views, URLs and templates

A view is an async function, a *handler*. Its arguments say what it needs from the request. These arguments are called *extractors*.

```rust
use axum::extract::{Path, State};
use axum::{routing::get, Router};
use rustango::http::shortcuts::{get_object_or_404, ShortcutError};

async fn post_detail(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
) -> Result<String, ShortcutError> {
    let post = get_object_or_404(Post::objects().where_(Post::id.eq(id)), &pool).await?;
    Ok(post.title)
}

rustango::register_url!("post-detail", "/posts/{id}");

pub fn routes(pool: Pool) -> Router {
    Router::new()
        .route("/posts/{id}", get(post_detail))
        .with_state(pool)
}
```

| Django | Rustango |
|---|---|
| `urlpatterns`, `path("posts/<int:id>/", ..)` | An axum `Router` with `.route("/posts/{id}", get(..))` |
| `include("blog.urls")` | `.merge(..)` or `.nest("/blog", ..)` |
| `name="post-detail"`, `reverse(..)` | `register_url!`, `reverse(..)` ([URL names](urls.md)) |
| `ListView`, `DetailView`, `CreateView`, `UpdateView`, `DeleteView` | The same names |
| `TemplateView`, `RedirectView`, `FormView` | The same names |
| `messages.success(..)` | `redirect_with_success(..)` in `rustango::http::messages` |

A list page for a model:

```rust
use rustango::templates::views::ListView;
use std::sync::Arc;

let tera = rustango::templates::extensions::html_tera_from_glob("templates/**/*")?;
let pages = ListView::for_model(Post::SCHEMA)
    .page_size(20)
    .search_fields(&["title", "body"])
    .allow_anonymous()
    .router("/posts", Arc::new(tera), pool);
```

You must say who may open a page: `allow_anonymous()`, `login_required()` or a permission. A view that says nothing stops the app when you mount it.

Templates use [Tera](https://keats.github.io/tera/). It looks much like the Django template language: `{% extends %}`, `{% block %}`, `{% for %}` and `{{ title }}` work the same way.

| Django template | Tera template |
|---|---|
| `{% url 'post-detail' post.id %}` | `{{ url(name='post-detail', id=post.id) }}` |
| `{% csrf_token %}` | `{{ csrf_input \| safe }}` |
| `{{ name\|default:"-" }}` | `{{ name \| default(value="-") }}` |
| `@register.filter` | `register_template_filter!` |

See [HTML views](html-views.md).

## Forms

```rust
use rustango::forms::FormErrors;
use rustango::Form;

#[derive(Form, Debug)]
#[form(validate = "check")]
pub struct Contact {
    #[form(min_length = 1, max_length = 64)]
    pub name: String,
    #[form(clean = "clean_email")]
    pub email: String,
    #[form(min = 0, max = 150)]
    pub age: Option<i32>, // Option = the field may stay empty
}

impl Contact {
    // One field: change the value or refuse it.
    fn clean_email(value: &str) -> Result<String, String> {
        Ok(value.trim().to_lowercase())
    }

    // The whole form.
    fn check(&self) -> Result<(), FormErrors> {
        let mut errors = FormErrors::default();
        if self.name == self.email {
            errors.add_non_field("Name and email are the same.");
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}
```

| Django | Rustango |
|---|---|
| `forms.Form` | `#[derive(Form)]` |
| `clean_email()` / `clean()` | `clean = "clean_email"` on the field / `validate = "check"` on the struct |
| `form.is_valid()`, `form.cleaned_data` | `Contact::parse(&data)` gives a typed struct or `FormErrors` |
| `ModelForm` | `CreateView` and `UpdateView`, or `ModelForm` in `rustango::forms` |
| Formsets | `parse_formset` in `rustango::forms::formset` |
| `{{ form.as_p }}` | None. You write the HTML with a loop over `form.fields` |

CSRF protection is on by itself in an admin with a login. For your own pages turn it on with `Cli::with_csrf()`. See [Security](security.md#protecting-against-csrf).

## Django REST framework

Serializers and ViewSets are part of Rustango, so there is no second package.

```rust
use rustango::api::viewset::ViewSet;
use rustango::prelude::*;
use rustango::Serializer;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    #[serializer(validate = "title_min_3")]
    pub title: String,
    #[serializer(source = "body")] // JSON key `content`, column `body`
    pub content: String,
}

impl PostSerializer {
    fn title_min_3(title: &String) -> Result<(), String> {
        if title.chars().count() < 3 {
            return Err("at least 3 characters".into());
        }
        Ok(())
    }
}

pub fn posts_api() -> axum::Router<()> {
    ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
        .serializer::<PostSerializer>()
        .filter_fields(&["status", "author"])
        .search_fields(&["title", "body"])
        .ordering_fields(&["id", "title"])
        .page_size(20)
        .permissions_for_model::<Post>()
        .tenant_router("/api/posts")
}
```

| Django REST framework | Rustango |
|---|---|
| `ModelSerializer` | `#[derive(Serializer)]` with `model = Post` |
| `read_only`, `write_only`, `source` | The same names |
| `SerializerMethodField` | `method = "function_name"` |
| `validate_title()` | `validate = "function_name"` |
| Nested serializer, `many=True`, `SlugRelatedField` | `nested`, `many = Child`, `slug = "name"` |
| `ModelViewSet` / `ReadOnlyModelViewSet` | `ViewSet` / `.read_only()` |
| `filterset_fields`, `search_fields`, `ordering_fields` | `filter_fields`, `search_fields`, `ordering_fields` |
| `DefaultRouter().register(..)` | `.router("/api/posts", pool)`, or `.tenant_router(..)` with the `tenancy` feature |
| `permission_classes`, `DjangoModelPermissions` | `.permissions_for_model::<Post>()` |
| `@action(detail=True)` / `detail=False` | `.detail_action(..)` / `.list_action(..)` |
| `get_queryset()` for the current user | [`filter_backend`](viewsets.md#scoping-rows-to-the-authenticated-principal), for example `OwnedBy` |
| `CursorPagination`, throttle classes | `.cursor_pagination("id")`, `.throttle_all(60, 60)` |
| drf-spectacular | [OpenAPI](openapi.md) is built in |

What differs:

- Failed validation answers `422`, not `400`.
- A ViewSet that lets anyone write does not mount, unless you say `allow_anonymous()`. Reading is open to all until you set permissions.
- There is no HTML page to browse the API. Use Swagger UI.

See [Serializers](serializers.md) and [ViewSets](viewsets.md).

## Users, permissions and sessions

This is the part that differs most. The ready-made users, roles and permissions come with the `tenancy` feature. An app without it has admin accounts for staff, but you write the user model and the login for everybody else. [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication) shows how.

| Django | Rustango |
|---|---|
| `@login_required` | `login_required("/login")` as a layer, or `login_required_or_401()` for an API (`tenancy`) |
| `@permission_required("blog.change_post")` | `permission_required("/login", "posts.change")` (`tenancy`) |
| `@user_passes_test(..)` | `user_passes_test("/login", \|u\| ..)` (`tenancy`) |
| `Group` | A role (`tenancy`) |
| `AbstractUser`, `AUTH_USER_MODEL` | [`Cli::user_model::<AppUser>()`](manage.md#custom-user-model-extra-columns-on-rustango_users) in a new project (`tenancy`) |
| `AUTHENTICATION_BACKENDS` | [Auth backends](auth-backends.md) (`tenancy`) |
| `request.session["theme"] = "dark"` | `session.set("theme", "dark")` with `CurrentSession` |
| `login(request, user)` / `logout(request)` | `session.login(user_id)` / `session.logout()` |
| `make_password` / `check_password` | `hash` / `verify` in `rustango::auth::passwords` |
| `AUTH_PASSWORD_VALIDATORS` | `rustango::auth::password_validators` |
| django-allauth, `djangorestframework-simplejwt` | [SSO](sso.md), [JWT](auth-jwt.md) |

```rust
use axum::{routing::get, Router};
use rustango::auth::decorators::{login_required, permission_required};

// Nobody signed in: a redirect to /login?next=...
let account = Router::new()
    .route("/account", get(|| async { "your account" }))
    .layer(login_required("/login"));

// Signed in, but without the right: 403.
let editors = Router::new()
    .route("/drafts", get(|| async { "drafts" }))
    .layer(permission_required("/login", "posts.change"));

let app: Router = account.merge(editors);
```

A permission has a short name, a *codename*. It is the table name, a dot and the action: `posts.view`, `posts.add`, `posts.change`, `posts.delete`.

Passwords are stored with argon2id. If you bring users with older hashes, a [password hasher](auth-passwords.md#moving-users-off-an-older-hash-format) can check the old format and store a new hash at the next login. See [Access decorators](auth-decorators.md) and [Sessions](auth-sessions.md).

## Signals

`pre_save`, `post_save`, `pre_delete` and `post_delete` exist, but **saving a row does not send them**. You send the signal after the write:

```rust
use rustango::orm::signals::{connect_post_save, send_post_save, PostSaveContext};

// Once, when the app starts:
connect_post_save::<Post, _, _>(|post, ctx| async move {
    if ctx.created {
        println!("new post: {}", post.title);
    }
});

// In the code that saves:
let mut post = Post::find_or_fail(1, &pool).await?;
post.title = "New title".into();
post.save(&pool).await?;
send_post_save(&post, PostSaveContext { created: false }).await;
```

For `transaction.on_commit`, use `rustango::sql::on_commit` inside an `atomic` block. See [Signals](orm.md#signals).

## Middleware

There is no `MIDDLEWARE` list. You add each layer to the router:

```rust
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::middleware::{from_fn, Next};
use axum::response::Response;

async fn add_version(req: Request, next: Next) -> Response {
    // Code here runs before the view.
    let mut res = next.run(req).await;
    // Code here runs after the view.
    res.headers_mut().insert("X-App-Version", HeaderValue::from_static("1.0"));
    res
}

pub fn with_version(app: axum::Router) -> axum::Router {
    app.layer(from_fn(add_version))
}
```

Mind the order. In Django the first entry of the list sees the request first. Here the layer you add **last** sees it first.

Ready-made layers cover security headers, CORS, allowed hosts, CSRF, compression, rate limits and more. See [Middleware](middleware.md).

## Celery tasks and jobs

A task is called a *job*. The queue can live in your database, so you need no Redis or RabbitMQ to start.

```rust
use rustango::jobs::{Job, JobError};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct WelcomeEmail {
    pub to: String,
}

impl Job for WelcomeEmail {
    const NAME: &'static str = "welcome_email";
    const MAX_ATTEMPTS: u32 = 3;

    async fn run(&self) -> Result<(), JobError> {
        println!("mail to {}", self.to);
        Ok(())
    }
}
```

| Celery | Rustango |
|---|---|
| `@shared_task` | A struct that implements `Job` |
| `task.delay(..)` | `queue.dispatch(&WelcomeEmail { to }).await?` |
| `apply_async(countdown=60)` / `eta=..` | `queue.enqueue(&job, Dispatch::after(..))` / `Dispatch::at(..)` |
| `max_retries` | `MAX_ATTEMPTS`. It counts the first try too |
| `celery worker` | `cargo run -- run-workers`. `runserver` runs the workers too |
| `celery beat` | `Scheduler` for "every 10 minutes"; cron times are in the crate [`rustango-schedules`](schedules.md) |
| Flower | The [Jobs page](jobs.md#the-jobs-page-in-the-admin) in the admin |
| `chain`, `group`, `chord` | None yet. A job can start another job |

Django's own Tasks API has the same shape: you define the work, then put it in a queue. As with Celery, a job can run twice, so make it safe to repeat. See [Background jobs](jobs.md).

## Settings and .env

| Django | Rustango |
|---|---|
| `settings.py` | `config/default.toml`, plus one file per environment, such as `config/prod_settings.toml` |
| `DJANGO_SETTINGS_MODULE` | `RUSTANGO_ENV=prod` picks the file |
| `django-environ` | `.env` is read at start. `RUSTANGO__SECTION__KEY` overrides `key` in `[section]` |
| `DATABASES` | `DB_HOST`, `DB_USER`, `DB_NAME` and so on, or `DATABASE_URL` |
| `DEBUG = True` | `RUSTANGO_ENV=dev` |
| `SECRET_KEY` | `RUSTANGO_SESSION_SECRET` signs cookies. `RUSTANGO_SECRET_KEY` encrypts stored secrets |
| `ALLOWED_HOSTS` | `allowed_hosts` in `[security]` |
| `from django.conf import settings` | `Settings`, a struct with typed fields |

Settings are data, not code: a TOML file cannot run a function. See [Scaffolding](scaffolding.md#layered-configuration).

## Tests

| Django | Rustango |
|---|---|
| `self.client.get("/ping/")` | `client.get("/ping").send().await` |
| `TestCase` (undoes the writes) | `with_rollback` |
| `TransactionTestCase` | `with_truncate_after` |
| `LiveServerTestCase` | `LiveServer` |
| `fixtures = [..]`, factory_boy | `Fixture`, the `Factory` trait |
| `mail.outbox` | `InMemoryMailer` |
| `override_settings` | `with_overridden` |
| `manage.py test`, pytest | `cargo test` |

```rust
use rustango::testkit::client::TestClient;

let app = axum::Router::new().route("/ping", axum::routing::get(|| async { "pong" }));
let client = TestClient::new(app);
let res = client.get("/ping").send().await;
assert_eq!(res.status, 200);
assert_eq!(res.text(), "pong");
```

`cargo test` does not make a test database for the whole run, as Django does. Many tests use SQLite in memory; for another database you give the address. See [Testing](testing.md).

## Multi-tenancy

One app that serves many customers, each with their own data, is part of the framework. In Django you would add a package such as django-tenants.

| django-tenants | Rustango |
|---|---|
| A PostgreSQL schema per tenant | The same, or a database per tenant on PostgreSQL, MySQL and SQLite |
| `SHARED_APPS` / `TENANT_APPS` | `scope = "registry"` on a shared model; all others belong to a tenant |
| `migrate_schemas` | `dbmigrate apply`: the shared tables, then every tenant |
| `create_tenant` | `create-tenant acme` |
| `connection.tenant` | The `TenantScope` extractor: `t.org` and `t.pool()` |

```rust
use axum::http::StatusCode;
use rustango::tenancy::extractors::TenantScope;

async fn count_posts(t: TenantScope) -> Result<String, StatusCode> {
    match Post::count(t.pool()).await {
        Ok(n) => Ok(format!("{} has {n} posts", t.org.slug)),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}
```

See [Multi-tenancy](tenancy.md).

## What is different or missing

**Rust itself**

- **You wait for the compiler.** The first build takes minutes, and each change needs a new build. `runserver` does not restart when you save a file; a tool such as cargo-watch can do that.
- **You learn ownership.** Rust asks who owns a value and who only borrows it. Expect to fight the compiler in the first weeks.
- **More is written down.** Types, `Option` for empty values, and `?` for errors. An error is a value you return, not an exception. In return the compiler finds many mistakes that Python shows only when the line runs.

**How the framework works**

- **Everything is async.** Each query ends with `.await`. Slow work that never waits, such as resizing an image, must not run in a handler: put it in a job.
- **You pass the database.** There is no global connection. A query takes `&pool`, so you see which database it uses.
- **No patching while the app runs.** You cannot replace a method from outside, and `mock.patch` has no counterpart. Tests hand in a stand-in, such as `InMemoryMailer`.
- **No class inheritance.** There are no abstract models that give fields to others, and no multi-table inheritance. Shared behaviour goes in a trait; shared fields are repeated.

**What Django has and Rustango does not**

| Missing today | Use instead |
|---|---|
| An interactive `shell` | A test or your own command. Planned |
| Composite primary keys | One key plus `unique_together`. Planned |
| Ready-made users without the `tenancy` feature | The code in Getting started, Step 14. Planned |
| Ready-made password reset pages | [Tokens and helpers](auth-flows.md); you write the pages. Planned |
| `.po` translation files | [JSON catalogs](i18n.md). `.po` files are planned |
| Oracle, Memcached | PostgreSQL, MySQL or SQLite; Redis, memory or database for the cache |
| The browsable API of Django REST framework | Swagger UI |
| A huge set of packages | General Rust crates; any axum or tower crate works |

Django is about twenty years old, with thousands of packages and far more books and answers online. Rustango is young and has not reached 1.0, so a new version can still change the API. The [roadmap](roadmap.md) has the full list of what is done and what is planned, feature by feature.

For speed measurements, see [Benchmarks](benchmarks.md). For a wider comparison, see [Why Rustango](why-rustango.md).
