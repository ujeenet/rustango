# Architecture: how a Rustango app is built

This page shows the parts of a Rustango app, the job of each part, and how they work together. It answers three questions:

1. Where do I put my code?
2. What does this structure ask of me?
3. What does it give me back?

It uses the blog from [Getting started](getting-started.md). You can read it before or after that guide.

> **New to a term here?** The [glossary](glossary.md) explains *model*, *router*, *middleware* and the rest in plain words.

## Table of contents

- [The big picture](#the-big-picture)
- [The files of a project](#the-files-of-a-project)
- [The layers and their jobs](#the-layers-and-their-jobs)
- [One feature through all the layers](#one-feature-through-all-the-layers)
- [The journey of a request](#the-journey-of-a-request)
- [Where does my code go?](#where-does-my-code-go)
- [What this architecture asks of you](#what-this-architecture-asks-of-you)
- [What this architecture gives you](#what-this-architecture-gives-you)
- [When the app grows](#when-the-app-grows)
- [Inside the framework](#inside-the-framework)
- [See also](#see-also)

---

## The big picture

The code is split into **layers**. A layer is a group of code with one job. A request goes down through the layers, and the answer comes back up.

Think of a restaurant:

| In the restaurant | In your app | Its job |
|---|---|---|
| The person at the door | **Middleware** | Checks everybody who comes in |
| The menu | **URLs** | Says what can be ordered, and who handles it |
| The waiter | **View** | Takes the order and brings the plate. Does not cook |
| The cook | **Service** | Knows the recipes: the rules of your business |
| The pantry | **Model** | Knows what is stored, and on which shelf |
| The plate | **Serializer** or **template** | Decides how the food looks when it leaves the kitchen |

The waiter does not walk into the pantry, and the pantry does not talk to the guests. That is the whole idea. The rest of this page is details.

```text
 browser, mobile app
      │  request                       ▲  answer
      ▼                                │
 ┌──────────────────────────────────────────┐
 │ middleware    log, limits, sign-in       │
 ├──────────────────────────────────────────┤
 │ URLs          which view answers?        │
 ├──────────────────────────────────────────┤
 │ view          reads the request,         │  ← serializer or template
 │               builds the answer          │    gives the answer its shape
 ├──────────────────────────────────────────┤
 │ service       your rules (optional)      │
 ├──────────────────────────────────────────┤
 │ model         rows as Rust structs       │
 └──────────────────────────────────────────┘
      │  SQL                           ▲  rows
      ▼                                │
   PostgreSQL, MySQL or SQLite
```

---

## The files of a project

`cargo rustango new myblog` and `cargo run -- startapp blog` give you these files. An **app** is a folder with one part of your product, such as the blog or the shop.

```text
myblog/
├── config/              settings: one file for each environment (dev, staging, prod)
├── migrations/          the history of your tables
└── src/
    ├── main.rs          starts the app: puts the pieces together
    ├── lib.rs           the list of your modules
    ├── urls.rs          joins the URLs of all apps
    ├── models.rs        models that belong to no app
    ├── views.rs         views that belong to no app
    └── blog/            one app
        ├── mod.rs
        ├── models.rs    its tables
        ├── views.rs     its views
        ├── urls.rs      its URLs
        ├── services.rs  its rules (you add this file when you need it)
        └── tests.rs     its tests
```

There is one program. `cargo run` starts the web server. `cargo run -- <command>` runs a command, such as `dbmigrate apply`. Both use the same models and the same settings.

---

## The layers and their jobs

| Layer | File | It does | It does not |
|---|---|---|---|
| **Middleware** | `main.rs`, `urls.rs` | Work that is the same for many requests: logs, rate limits, security headers, sign-in | Know about posts or orders |
| **URLs** | `urls.rs` | Connect a path and a method (`GET`, `POST`) to a view | Hold any logic |
| **View** (also called *handler*) | `views.rs` | Read the request, call a service or a model, choose the status code | Hold business rules |
| **Service** | `services.rs` | Hold the rules: "a post with no text cannot go live" | Know about HTTP or JSON |
| **Model** | `models.rs` | Describe a table; read and write its rows | Know who is asking |
| **Serializer** | `*_serializer.rs` | Choose which fields go out as JSON; check the JSON that comes in | Save rows |
| **Template** | `templates/` | Turn data into an HTML page | Read the database |

You do not write all of them for every feature. For the usual "list, show, create, change, delete", two ready-made parts do the work of the view:

- A [**ViewSet**](viewsets.md) turns a model into a JSON API.
- [**HTML views**](html-views.md) turn a model into web pages.

And the [**admin**](admin.md) turns every model into a back office, without a view at all.

**Why is the service optional?** If your view only loads a post and shows it, a service would be an empty box. Rustango does not create the file and does not ask for it. Add it when a rule appears, or when two places need the same rule.

---

## One feature through all the layers

Let us add a "publish" button to the blog. The rule: a post with no text cannot go live.

**1. The model** says what is stored. `src/blog/models.rs`:

```rust
use rustango::prelude::*;

#[derive(Model, Clone, Debug)]
#[rustango(table = "posts", display = "title")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: String,
    #[rustango(max_length = 20, default = "'draft'")]
    pub status: String,   // draft | published
}
```

**2. The service** holds the rule. It knows nothing about the web, so a background job or a command can call it too. `src/blog/services.rs`:

```rust
use rustango::prelude::*;
use rustango::sql::{ExecError, Pool};

use super::models::Post;

pub enum PublishError {
    NotFound,
    EmptyBody,
    Database(ExecError),
}

/// The rule: a post with no text cannot go live.
pub async fn publish(pool: &Pool, id: i64) -> Result<Post, PublishError> {
    let found = Post::objects()
        .where_(Post::id.eq(id))
        .first(pool)
        .await
        .map_err(PublishError::Database)?;
    let mut post = found.ok_or(PublishError::NotFound)?;
    if post.body.trim().is_empty() {
        return Err(PublishError::EmptyBody);
    }
    post.status = "published".to_owned();
    post.save(pool).await.map_err(PublishError::Database)?;
    Ok(post)
}
```

A **pool** is a set of open database connections. Think of taxis at a station: you take one, use it, and it goes back for the next person.

**3. The view** translates between the web and the service. It has no rule of its own. `src/blog/views.rs`:

```rust
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use rustango::http::api_errors::ApiError;
use rustango::sql::Pool;
use serde_json::{json, Value};

use super::services::{self, PublishError};

pub async fn publish(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    match services::publish(&pool, id).await {
        Ok(post) => Ok(Json(json!({ "title": post.title, "status": post.status }))),
        Err(PublishError::NotFound) => Err(ApiError::not_found("no such post")),
        Err(PublishError::EmptyBody) => Err(ApiError::validation("write some text first")),
        // The details go to the log. The client only sees "500".
        Err(PublishError::Database(e)) => Err(ApiError::logged(
            StatusCode::INTERNAL_SERVER_ERROR,
            "publish a post",
            e,
        )),
    }
}
```

Rust helps here. Add a new error to `PublishError`, and this `match` stops compiling until the view answers it. You cannot forget a case.

**4. The URL** connects the path to the view. `src/blog/urls.rs`:

```rust
use axum::routing::post;
use axum::Router;
use rustango::sql::Pool;

use super::views;

pub fn post_routes(pool: Pool) -> Router {
    Router::new()
        .route("/posts/{id}/publish", post(views::publish))
        .with_state(pool)
}
```

Add `pub mod services;` to `src/blog/mod.rs`, and mount the routes in `src/main.rs` under `/api`, as in [Step 12b](getting-started.md#12b-mount-the-routes) of the guide.

Now three people press the button:

| Request | Answer |
|---|---|
| Post 1 has a text | `200 {"status":"published","title":"Hello"}` |
| Post 2 is empty | `422 {"error":"validation_failed","message":"write some text first","status":422}` |
| Post 99 does not exist | `404 {"error":"not_found","message":"no such post","status":404}` |

> **Before you put this online:** this URL has no sign-in yet, so anybody could publish. Add the guard from [Step 14e](getting-started.md#14e-protect-the-post-writes), or an [access decorator](auth-decorators.md).

---

## The journey of a request

Here is what happens to `POST /api/posts/1/publish`:

1. The server accepts the connection. The request gets an **id**, so you can find it in the logs.
2. It passes your **middleware**, from the outside in. A client that sends too many requests stops here with a `429`.
3. The **router** compares the path and the method with your URLs. No path matches: `404`. The path exists but not for this method: `405`. In both cases your code is not called.
4. The **extractors** of the view run. An extractor is an argument that reads one part of the request: `Path(id)` reads the `1` from the URL. If the URL says `/posts/banana/publish`, the answer is `400` and your code is not called.
5. The **view** calls the **service**.
6. The service asks the **model**. The ORM writes the SQL for your database and takes a connection from the pool.
7. The row comes back as a Rust struct. The view turns it into JSON.
8. The answer goes back up through the same middleware. This is where security headers are added.

If your code panics (Rust's word for "crashes") in the middle, only this request fails, with a `500`. The server keeps running. See [Middleware: ordering](middleware.md#ordering-matters) for the order of the layers.

---

## Where does my code go?

| I want to... | Put it in | Read |
|---|---|---|
| Store a new kind of thing | `models.rs`, then `cargo run -- dbmigrate make` | [Models](models.md), [Migrations](migrations-v2.md) |
| Give a model HTML pages | `cargo run -- make:views` | [HTML views](html-views.md) |
| Let visitors switch the language | `i18n::set_language_router` | [A language switcher](i18n.md#a-language-switcher) |
| Give a JSON API to a model | A ViewSet: `cargo run -- make:viewset` | [ViewSets](viewsets.md) |
| Show a model as web pages | HTML views and `templates/` | [HTML views](html-views.md) |
| Edit rows by hand, for the team | Nothing to write: the admin does it | [Admin](admin.md) |
| Hide or rename a field in the JSON | A serializer: `cargo run -- make:serializer` | [Serializers](serializers.md) |
| Check one field of the input | The serializer (JSON) or the form (HTML) | [Validation](viewsets.md#validation) |
| Write a rule that needs several rows | `services.rs` | [this page](#one-feature-through-all-the-layers) |
| Change several rows, all or nothing | A transaction inside the service | [Transactions](transactions.md) |
| Do slow work, such as sending an email | A job: `cargo run -- make:job` | [Jobs](jobs.md) |
| Do something every night | A schedule | [Schedules](schedules.md) |
| Do the same thing for every request | A middleware: `cargo run -- make:middleware` | [Middleware](middleware.md) |
| Change a value between dev and prod | `config/*.toml`; secrets in environment variables | [Settings](scaffolding.md#layered-configuration) |

Not sure if something is a view or a service? Ask: "would this still be true if there were no web?" *A post with no text cannot go live* is true without a web page, so it is a service. *Answer 422* is only true on the web, so it is the view.

---

## What this architecture asks of you

Every structure has rules. These rules are **checked**, by the compiler or by Rustango:

- **Every table has a model.** The admin, the API and the migrations all read the model. (For tables you only know while the app runs, there are [dynamic models](runtime-models.md).)
- **Every module is named** in `lib.rs`, or in the `mod.rs` of its app. Rust does not compile a file that nobody names, so a model in such a file does not exist for the app. `startapp` writes this line for you.
- **Tables change through migrations.** You change the struct, then `dbmigrate make` writes the change to a file. `cargo run -- check` tells you when you forgot.
- **You say who may write.** A ViewSet with writes does not start until you choose a permission, and an HTML view does not start until you say who may use it. An open door must be a decision, not an accident.
- **Production needs its secrets.** The server does not invent a session key on production. See [Deploy](getting-started.md#step-18-deploy-to-production).
- **Database calls are `async`.** You write `.await` after them. While one request waits for the database, the server works on others.

These rules are **habits**. Nothing stops you, but your future self will say thank you:

- Views stay short. If a view is longer than your screen, a service wants to come out.
- Services do not use HTTP types such as `Json` or `StatusCode`.
- An app uses the services of another app, not its tables.

---

## What this architecture gives you

- **One model, many uses.** You describe `Post` once. The table, the admin page, the JSON API, the HTML pages and the [API description](openapi.md) all come from it.
- **Mistakes show up early.** A wrong type or a typo in `Post::title` is a compile error on your computer, not a phone call at night.
- **You can change one layer alone.** A new JSON shape changes the serializer. A new rule changes the service.
- **You can choose the database.** The same models work on PostgreSQL, MySQL and SQLite. You can run your tests on SQLite, which needs no server.
- **You can test without a network.** A test sends a request to the router in memory. See [Testing](testing.md).
- **You can leave the road.** The router is a normal [axum](https://docs.rs/axum) router, so any axum code fits. When the ORM is not enough, there is [raw SQL](orm.md).

And what does it cost? There are more files than in a one-file script, and Rust takes time to compile. For a tiny tool with one page, this is too much. For an app that lives for years, the files pay you back.

---

## When the app grows

You do not need these on day one. You can add each of them later, without a new structure.

**More apps.** Run `startapp shop`. Each app has its own models, views and URLs. One app can be read, tested and deleted without opening the others.

**Slow work moves to jobs.** The view saves the row, puts a job in the queue and answers at once. A **worker** does the job in the background. The queue can live in your own database, so you need no extra server. See [Jobs](jobs.md).

```text
 request ──▶ view ──▶ service ──▶ database
                         │
                         └──▶ job queue ──▶ worker ──▶ email, reports, ...
```

**More servers.** Run several copies of the same program behind a load balancer (it shares the requests between them). Keep shared things in shared places: rows and jobs in the database, uploaded files in [storage](files.md), not on the disk of one server. See [Kubernetes](deploying-kubernetes.md).

**Many customers in one app.** This is called **multi-tenancy**: each customer (a *tenant*) sees only their own data, like flats in one building. Rustango finds the tenant from the address and gives the view that tenant's database. Your layers stay the same. See [Multi-tenancy](tenancy.md).

---

## Inside the framework

You can skip this part. It helps when you read Rustango's own code or look for a module.

| Module | What lives there |
|---|---|
| `rustango::core`, `query`, `sql`, `orm` | The model description, the query builder, the SQL for each database, helpers |
| `rustango::migrate` | Migrations |
| `rustango::api`, `forms`, `templates` | ViewSets and serializers, HTML forms, pages |
| `rustango::http`, `middleware` | Errors, uploads, static files; the ready-made layers |
| `rustango::auth` | Passwords, sessions, tokens, API keys |
| `rustango::admin` | The back office |
| `rustango::tenancy` | Many customers in one app |
| `rustango::jobs`, `scheduler`, `email`, `storage`, `cache` | Work outside the request, and services around the app |
| `rustango::manage`, `server`, `config` | Commands, the web server, settings |

Three facts explain most of the "magic":

- `#[derive(Model)]` writes code when you compile: the typed columns (`Post::title`), the queries, and a description of the table.
- That description also goes on a list inside your program. The admin and the migrations read the list. This is how they know your models without a setup file.
- Most parts are **features** you can switch off in `Cargo.toml`. Code you switch off is not compiled.

---

## See also

- [Getting started](getting-started.md): build this blog, step by step
- [Scaffolding](scaffolding.md): the project templates and every generated file
- [Common tasks](common-tasks.md): "how do I ...?", one line and one link each
- [API conventions](api-conventions.md): how names and errors work in the framework
- [Why Rustango](why-rustango.md): what it is good at, and what it is not
