# Coming from Laravel

You know Laravel. This page maps each Laravel idea to the Rustango one, with a short example. It is a map, not a tutorial: every row links to the guide that has the full story. For a longer side-by-side of models, queries, validation, REST, jobs and deploy, read [Why Rustango](why-rustango.md#ergonomics-side-by-side).

> **New to a term here?** *handler*, *extractor*, *tenant*, *codename* — see the [glossary](glossary.md).

## Table of contents

- [Routes and controllers](#routes-and-controllers)
- [Eloquent and the ORM](#eloquent-and-the-orm)
- [Migrations](#migrations)
- [Artisan](#artisan)
- [Blade and views](#blade-and-views)
- [Middleware](#middleware)
- [Validation and forms](#validation-and-forms)
- [Auth, guards and policies](#auth-guards-and-policies)
- [Queues, jobs and the scheduler](#queues-jobs-and-the-scheduler)
- [Mail, storage and cache](#mail-storage-and-cache)
- [Config and .env](#config-and-env)
- [Testing](#testing)
- [Deploy](#deploy)
- [What works differently](#what-works-differently)

---

## Routes and controllers

| Laravel | Rustango |
|---|---|
| `routes/web.php`, `Route::get(...)` | An axum `Router` with `.route("/posts/{id}", get(show))` |
| A controller method | An async function, a *handler*. Its arguments are *extractors* (`State`, `Path`, `Json`) |
| `Route::resource('posts', ...)` | A [`ViewSet`](viewsets.md) for JSON, the [template views](html-views.md) for HTML |
| Named routes, `route('post.show', $id)` | `register_url!` and `reverse` ([URL names](urls.md)) |
| `php artisan route:list` | `manage showurls` |

```rust
use axum::{extract::{Path, State}, routing::get, Router};
use rustango::prelude::*;
use rustango::sql::Pool;

async fn show(State(pool): State<Pool>, Path(id): Path<i64>) -> String {
    match Post::find_or_fail(id, &pool).await {
        Ok(post) => post.title,
        Err(_) => "not found".to_owned(),
    }
}

let app = Router::new().route("/posts/{id}", get(show)).with_state(pool);
```

There is no route file the framework reads for you. You build the `Router` in Rust and hand it to `Cli::new().api(...)`. A handler is a plain function, so you can call it from a test.

## Eloquent and the ORM

A model is a struct with `#[derive(Model)]`. The struct is the schema: there is no `$fillable` list and no `$casts` array, because each field already has a Rust type. See [Models](models.md) and the [ORM cookbook](orm.md).

Rustango has the Eloquent-style shortcuts too. They come from `use rustango::prelude::*;` (the `ModelShortcuts`, `PkShortcuts` and `SoftDeleteShortcuts` traits) and take the pool as the last argument:

| Laravel | Rustango |
|---|---|
| `Post::all()` | `Post::all(&pool)` |
| `Post::find(1)` | `Post::find(1, &pool)`, an `Option` |
| `Post::findOrFail(1)` | `Post::find_or_fail(1, &pool)` |
| `Post::first()` / `latest('created_at')->first()` | `Post::first(&pool)` / `Post::latest("created_at", &pool)` |
| `Post::count()` / `exists()` | `Post::count(&pool)` / `Post::exists(&pool)` |
| `Post::pluck('title')` | `Post::pluck::<String>("title", &pool)` |
| `Post::paginate(15)` | `Post::paginate(page, 15, &pool)`, rows and the total |
| `Post::chunk(100, fn)` | `Post::chunk(100, &pool, \|rows\| async move { Ok(()) })` |
| `$post->increment('views')` | `post.increment("views", 1, &pool)` |
| `$post->replicate()` | `post.replicate()` |
| `$post->fresh()` / `refresh()` | `post.fresh(&pool)` / `post.refresh_from_db(&pool)` |
| `firstOrCreate`, `updateOrCreate` | `get_or_create`, `first_or_create`, `update_or_create` on a query |
| `upsert` | `post.upsert_on(&pool)`, `Post::bulk_upsert(..)` |
| `SoftDeletes` | A `deleted_at` column; `soft_delete`, `restore`, `force_delete`, `with_trashed`, `only_trashed` |
| `DB::transaction(fn)` | `atomic(&pool, ..)` ([Transactions](transactions.md)) |

Filters and eager loading use typed columns:

```rust
let posts = Post::objects()
    .where_(Post::status.eq("published"))
    .select_related(Post::author)
    .order_by(Post::created_at.desc())
    .limit(10)
    .fetch(&pool)
    .await?;
```

A column name that is wrong does not compile. A relation never loads on its own: `post.author.value()` is `None` until you `select_related` it, so there is no hidden N+1.

## Migrations

| Laravel | Rustango |
|---|---|
| A migration file you write by hand | `manage dbmigrate make`: the file is generated from the model diff |
| `php artisan migrate` | `manage dbmigrate apply` (engine v2) |
| `php artisan migrate:rollback` | `manage dbmigrate down` |
| `php artisan migrate:status` | `manage dbmigrate status` |
| `php artisan db:seed` | `Cli::seed(hook)`, which runs on every `runserver` start |

Engine v2 is the current engine: it writes the migration from your models, checks it, and refuses unsafe steps such as dropping a table that other tables reference. See [Migrations (engine v2)](migrations-v2.md). The older `makemigrations` / `migrate` verbs belong to engine v1; see [Migrations](migrations.md) and [Switch to engine v2](migrations-v2-switch.md).

## Artisan

Your binary is the command line. `Cli::new()...run()` in `src/main.rs` gives you `manage <verb>`:

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new().api(urls::api()).run().await
}
```

| Artisan | Rustango |
|---|---|
| `artisan serve` | `cargo run -- runserver` |
| `artisan make:job`, `make:middleware`, `make:notification`, `make:test` | `manage make:job`, `make:middleware`, `make:notification`, `make:test` |
| `artisan queue:work` / `schedule:work` | `manage run-workers` |
| `artisan route:list` | `manage showurls` |
| `artisan db` | `manage dbshell` |
| `artisan tinker` | None. Write a test or a small `manage` verb |

All verbs are in the [`manage` reference](manage.md).

## Blade and views

Templates are [Tera](https://keats.github.io/tera/), a Jinja-style engine: `{{ title }}`, `{% for post in object_list %}`, `{% extends "base.html" %}`. Output is escaped when you load templates with `html_tera_from_glob`. The [template views](html-views.md) (`ListView`, `DetailView`, `CreateView`, `UpdateView`, `DeleteView`) do the paging, filtering and form handling for a model:

```rust
use rustango::templates::views::ListView;
use std::sync::Arc;

let tera = rustango::templates::extensions::html_tera_from_glob("templates/**/*")?;
let app = ListView::for_model(Post::SCHEMA)
    .page_size(20)
    .search_fields(&["title", "body"])
    .allow_anonymous()
    .router("/posts", Arc::new(tera), pool);
```

In a template, `{{ url(name='post-detail', id=post.id) }}` is the `route()` helper. There are no Blade components or `@can` directives; use a Tera macro or an include.

## Middleware

Middleware is a tower layer. Add it with `router.layer(..)`. For app code the shortest form is `from_fn`:

```rust
use axum::{body::Body, http::{HeaderValue, Request}, middleware::{from_fn, Next}, response::Response};

async fn add_app_version(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    resp.headers_mut()
        .insert("X-App-Version", HeaderValue::from_static(env!("CARGO_PKG_VERSION")));
    resp
}

let app = router.layer(from_fn(add_app_version));
```

| Laravel | Rustango |
|---|---|
| Middleware groups, `web` / `api` | The order of `.layer(..)` calls; the last one added runs first |
| `throttle`, `cors`, `TrustHosts`, `VerifyCsrfToken` | Built-in layers: rate limit, CORS, host validation, CSRF, security headers |

See [Middleware](middleware.md) for the catalog and the ordering rules.

## Validation and forms

| Laravel | Rustango |
|---|---|
| A Form Request with `rules()` | A `#[derive(Serializer)]` struct; a bad body is a `422` |
| `'title' => 'min:3'` | `#[serializer(validate = "title_min_3")]` calls a plain function |
| `$request->validated()` | The deserialized struct: it already has the right types |
| `php artisan make:request` | `manage make:serializer` / `make:form` |

The [serializer example](why-rustango.md#request-bodies-and-validation) shows the whole thing. Rules are Rust code, not strings, so a typo in a rule name is a compile error. See [Serializers](serializers.md).

## Auth, guards and policies

| Laravel | Rustango |
|---|---|
| `auth` middleware | `login_required("/login")`, or `login_required_or_401()` for an API |
| `can:` middleware / `Gate` | `permission_required("/login", "posts.change")`, or the `_or_403` form for an API |
| A Policy class | Permission codenames that belong to roles; `permissions_for_model::<Post>()` on a ViewSet |
| Guards (`session`, `sanctum`) | Sessions, JWT, API keys and HMAC: [Sessions](auth-sessions.md), [JWT](auth-jwt.md), [API keys](auth-api-keys.md) |

```rust
use axum::{routing::get, Router};
use rustango::auth::decorators::login_required;

let app = Router::new()
    .route("/dashboard", get(dash))
    .layer(login_required("/login"));   // anonymous → 302 /login?next=...
```

These gates need the `tenancy` feature.

A policy is code; a codename is data you can change at runtime in the admin. A per-row rule such as "only the author may edit" needs an object-permission hook. See [Access decorators](auth-decorators.md) and [Security](security.md).

## Queues, jobs and the scheduler

| Laravel | Rustango |
|---|---|
| A job class with `handle()` | A struct that implements `Job`, with `async fn run` |
| `PostJob::dispatch($data)` | `queue.dispatch(&WelcomeEmail { to })` |
| `queue:work` under Supervisor | `manage run-workers`, or the same workers inside `runserver` |
| `Schedule::call(...)->hourly()` | `Scheduler::new()` and `s.every("name", period, \|\| async { prune().await })` |
| Failed jobs table, `tries` | Retries with a backoff and a `MAX_ATTEMPTS` per job |

The job, the queue and the scheduler are wired in `Cli`, as in [Why Rustango](why-rustango.md#a-queued-job-and-the-scheduler). The scheduler has `every(period)` only; cron expressions are in the add-on crate [`rustango-schedules`](schedules.md). See [Background jobs](jobs.md).

## Mail, storage and cache

| Laravel | Rustango |
|---|---|
| `Mail::to($u)->send(new Welcome)` | `Email::new().to(..).subject(..).body(..).send(&mailer).await?` |
| `Storage::put($path, $bytes)` | `store.save("avatars/7.png", &bytes).await?` |
| `Storage::url($path)` | `store.url("avatars/7.png")` |
| `Cache::remember($k, $ttl, fn)` | `get_or_set(&*cache, "k", \|\| async { compute().await }, Some(ttl))` |
| `Cache::get` / `put` / `forget` | `cache.get` / `cache.set` / `cache.delete` |

```rust
use rustango::email::Email;

let email = Email::new()
    .to("ada@example.com")
    .from("noreply@example.com")
    .subject("Welcome")
    .body("Thanks for signing up.");
email.send(&mailer).await?;
```

The backend (for example SMTP or a file for mail, local disk or S3 for storage) is a setting, not code. See [Email](email.md), [Files](files.md) and [Caching](caching.md).

## Config and .env

| Laravel | Rustango |
|---|---|
| `config/*.php` | `config/default.toml`, plus `config/<tier>_settings.toml` for a tier such as `prod` |
| `.env` and `env('X')` | `.env` loaded at start; any setting can be set as `RUSTANGO__SECTION__KEY` |
| `config('mail.host')` | A typed `Settings` struct, read once at start |

Secrets stay out of git: put `RUSTANGO__MAIL__SMTP_PASSWORD` in `.env` or in your host's secret store. See [Getting started](getting-started.md) and [Security](security.md).

## Testing

| Laravel | Rustango |
|---|---|
| `$this->get('/ping')->assertOk()` | `client.get("/ping").send().await` and `assert_eq!(res.status, 200)` |
| `RefreshDatabase` / `DatabaseTransactions` | `with_rollback!(&pool, \|tx\| { .. })`: the test's writes roll back |
| Pest / PHPUnit | `cargo test`, or `cargo nextest run` |

```rust
use rustango::testkit::client::TestClient;

let client = TestClient::new(app());
let res = client.get("/ping").send().await;
assert_eq!(res.status, 200);
```

`TestClient` runs the router in the same process, through your real middleware and handlers, with no socket. See [Testing](testing.md).

## Deploy

| Laravel | Rustango |
|---|---|
| PHP, PHP-FPM, Nginx, Composer on the server | One binary from `cargo build --release` |
| `php artisan optimize` | Nothing to warm up |
| Supervisor for queue workers | The same binary: `run-workers` |
| `php artisan down` / `up` | Your load balancer or orchestrator |

Copy the binary, set the environment, run `manage dbmigrate apply`, start it. The same binary is the web server, the worker and the command line. See [Deploying on Kubernetes](deploying-kubernetes.md).

## What works differently

- **Types do the checking.** A field has a Rust type, a column is a typed value, a request body is a struct. Most of what Laravel checks when a request arrives, Rustango checks when you compile.
- **Compile-time errors, not runtime ones.** A wrong column, a wrong argument type or a missing `await` stops the build. The cost is a slower edit-and-run loop: you wait for the compiler, not for a refresh.
- **No runtime magic.** There are no facades, no `__call`, no model events that fire by themselves, no lazy relation loading. If a query runs, you can find it in the code. Saving a model does not send a `post_save` signal on its own; you send it.
- **Pass the pool.** There is no global database connection. Queries take a `&Pool` (or a transaction), so which database and which tenant is always visible at the call site.
- **Tenancy is part of the framework.** One schema or one database per tenant, tenant-scoped permissions and per-tenant jobs are built in, not a package. See [Tenancy](tenancy.md).
- **Where Laravel is ahead.** The ecosystem is far larger, there is no `tinker`, and the scheduler is simpler. See [Why Rustango](why-rustango.md#where-laravel-is-ahead).
