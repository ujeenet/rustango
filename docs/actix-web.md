# Rustango with actix-web

Rustango's web server is built on axum. But the database half of Rustango does
not need axum at all. You can use the ORM, the pool, the cache and migrations
from an [actix-web](https://actix.rs) app.

This page builds a small shop on actix-web, step by step. At the end you have a
runnable app with a product list, a "create product" endpoint, a shopping cart
kept in a session, and migrations.

> **New to a term here?** *pool*, *migration*, *handler*, *session* — see the
> [glossary](glossary.md).

## Table of contents

- [Should you use actix-web?](#should-you-use-actix-web)
- [What works and what does not](#what-works-and-what-does-not)
- [Step 1: Cargo.toml](#step-1-cargotoml)
- [Step 2: the model](#step-2-the-model)
- [Step 3: pool settings come first](#step-3-pool-settings-come-first)
- [Step 4: list and create handlers](#step-4-list-and-create-handlers)
- [Step 5: a small session on the database cache](#step-5-a-small-session-on-the-database-cache)
- [Step 6: main and migrations](#step-6-main-and-migrations)
- [Run it](#run-it)
- [Measured numbers](#measured-numbers)
- [See also](#see-also)

---

## Should you use actix-web?

Short answer: use axum unless you have a reason not to.

**Speed is not a reason.** Rustango on actix-web serves the same number of
requests per second as Rustango on axum. Most real endpoints wait for the
database. The database does not care which web framework sent the query. It is
like two delivery vans stuck in the same traffic jam: the faster engine does
not help.

actix-web does use a bit less CPU and memory per request. Its HTTP stack is
smaller, and it runs none of Rustango's safety layers (security headers, error
format, panic guard and so on). So part of that saving is work you would have
to add back by hand.

**Good reasons to pick actix-web:**

- You already have an actix-web app and want a better ORM in it.
- Your team knows actix-web well.
- You only want the ORM and migrations, not a full framework.

**Good reasons to stay on axum:** you want the admin, ready-made sessions and
login, multi-tenancy, the `manage` command line, or the security defaults. None
of these work on actix-web.

## What works and what does not

**Works on actix-web** (no axum in your build at all):

| Part | Notes |
|---|---|
| The ORM | `#[derive(Model)]`, `find`, `objects().where_(..).order_by(..).limit(..).fetch(..)`, `save`, transactions. See [The ORM](orm.md). |
| `rustango::sql::Pool` | One pool, shared by every actix worker. |
| `DatabaseCache` | A key/value cache in a database table. Feature `cache`. See [Caching](caching.md). |
| Migrations | `rustango::manage::migrate::run` gives you `dbmigrate make`, `dbmigrate apply`, `dbmigrate status` and the other verbs. See [Migrations engine v2](migrations-v2.md). |
| All three databases | PostgreSQL, MySQL and SQLite. |

**Axum only** (does not work on actix-web):

| Part | What to do instead |
|---|---|
| `manage::Cli` and `#[rustango::main]` | Use `#[actix_web::main]` and call `manage::migrate::run` yourself ([Step 6](#step-6-main-and-migrations)). |
| The admin | No replacement. |
| `SessionLayer`, `CurrentSession`, login flows | Build a small session yourself ([Step 5](#step-5-a-small-session-on-the-database-cache)). |
| `rustango::http::Json`, `ShortcutError` | Use actix's `web::Json` and your own error type. |
| Tenancy extractors | No replacement. |
| Middleware: security headers, CSRF, error format, access log | Use actix middleware, or write your own. |

## Step 1: Cargo.toml

The key part is `default-features = false`. Rustango's default features
include the web server. Turn them off, then pick a database and the cache.

```toml
[package]
name = "shop"
version = "0.1.0"
edition = "2021"

[dependencies]
# Pick one or more: "postgres", "mysql", "sqlite". "cache" gives DatabaseCache.
rustango = { version = "0.98", default-features = false, features = ["postgres", "cache"] }
actix-web = { version = "4", default-features = false, features = ["macros", "cookies"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
chrono = { version = "0.4", default-features = false, features = ["serde", "clock"] }
uuid = { version = "1", features = ["v4"] }
```

Want to check that axum really is gone? Run `cargo tree | grep axum`. It
prints nothing.

## Step 2: the model

A model is a Rust struct that maps to a table. One struct, one table.
All the snippets on this page go into one file, `src/main.rs`, in this order.

```rust
use chrono::{DateTime, Utc};
use rustango::prelude::*;
use serde::Serialize;

#[derive(Model, Clone, Debug, Serialize)]
#[rustango(table = "products")]
pub struct Product {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    /// Money as whole cents: 1999 means 19.99. No rounding surprises.
    pub price_cents: i64,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

`Auto<..>` means "the database fills this in". The id comes from the database,
and `created_at` is set when the row is first saved.

## Step 3: pool settings come first

A **pool** is a set of open database connections that requests share. Think of
a taxi rank: a request takes a taxi (a connection), rides to the database, and
gives the taxi back. Opening a new connection is slow, so the pool keeps them
waiting at the rank.

On axum, `Cli` sets the pool up for you. On actix-web you do it yourself, with
one call, **before** the first `Pool::connect`:

```rust
// The first lines of `main` (the whole `main` is in Step 6).
let mut tuning = rustango::sql::PoolTuning::default();
tuning.max_connections = Some(16); // the size of the taxi rank
rustango::sql::configure_pools(tuning);
```

Why first? Two reasons.

1. **Every pool reads these settings when it opens.** A pool opened earlier
   uses the defaults instead, and Rustango logs a warning about it.
2. **On SQLite, this call turns off SQLite's memory statistics.** With them
   on, every SQLite memory allocation takes one lock shared by the whole
   process. A busy list endpoint then spends most of its time waiting in line
   for that lock. If a SQLite pool is already open, the call cannot turn them
   off any more.

Only the first call counts. Environment variables such as
`RUSTANGO_DB_MAX_CONNECTIONS` still win over the values you pass, so you can
change the size at deploy time. All the settings are in
[Database tuning](database-tuning.md#the-parameters).

## Step 4: list and create handlers

First, an error type. actix-web turns it into an HTTP response.

```rust
use actix_web::http::StatusCode;
use actix_web::ResponseError;

#[derive(Debug)]
enum ApiError {
    NotFound,
    Db(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("not found"),
            Self::Db(e) => f.write_str(e),
        }
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// Any error with a message becomes a 500.
fn db<E: std::fmt::Display>(e: E) -> ApiError {
    ApiError::Db(e.to_string())
}
```

A real app should log the error and send a short message, not the database
text. We keep it short here.

Now the shared state and two handlers. `AppState` holds the pool and the cache.
actix-web gives every handler a reference to it through `web::Data`.

```rust
use actix_web::{get, post, web, HttpResponse};
use rustango::cache::DatabaseCache;
use rustango::sql::Pool;
use serde::Deserialize;

struct AppState {
    pool: Pool,
    cache: DatabaseCache,
}

type ApiResult = Result<HttpResponse, ApiError>;

/// GET /products: the first 50 products, by name.
#[get("/products")]
async fn list_products(st: web::Data<AppState>) -> ApiResult {
    let products = Product::objects()
        .order_by(Product::name.asc())
        .limit(50)
        .fetch(&st.pool)
        .await
        .map_err(db)?;
    Ok(HttpResponse::Ok().json(products))
}

#[derive(Deserialize)]
struct NewProduct {
    name: String,
    price_cents: i64,
}

/// POST /products with {"name": "Teapot", "price_cents": 1999}.
#[post("/products")]
async fn create_product(st: web::Data<AppState>, input: web::Json<NewProduct>) -> ApiResult {
    let input = input.into_inner();
    if input.name.trim().is_empty() || input.price_cents < 0 {
        return Ok(HttpResponse::BadRequest().body("need a name and a price of 0 or more"));
    }
    let mut product = Product {
        id: Auto::default(),
        name: input.name,
        price_cents: input.price_cents,
        created_at: Auto::default(),
    };
    product.save(&st.pool).await.map_err(db)?;
    Ok(HttpResponse::Created().json(product))
}
```

`save` sees that `id` is not set yet, so it inserts a new row. After the call,
`product.id` and `product.created_at` hold the values the database chose.

## Step 5: a small session on the database cache

A **session** is how a server remembers one visitor between requests. The
browser keeps a random id in a cookie. The server keeps the data under that id.
Like a coat check: you hold the ticket, they hold the coat.

Rustango's ready-made sessions are axum only. But a small session is easy to
build on `DatabaseCache`. Here it keeps a shopping cart.

```rust
use std::time::Duration;

use actix_web::cookie::{Cookie, SameSite};
use actix_web::HttpRequest;
use rustango::cache::Cache;

const CART_COOKIE: &str = "cart";
const CART_TTL: Duration = Duration::from_secs(7 * 24 * 3600); // one week

#[derive(Default, Serialize, Deserialize)]
struct Cart {
    product_ids: Vec<i64>,
}

/// The visitor's cart id and cart. A new visitor gets a fresh id and an empty cart.
async fn load_cart(cache: &DatabaseCache, req: &HttpRequest) -> Result<(String, Cart), ApiError> {
    if let Some(cookie) = req.cookie(CART_COOKIE) {
        let id = cookie.value().to_owned();
        if let Some(raw) = cache.get(&format!("cart:{id}")).await.map_err(db)? {
            return Ok((id, serde_json::from_str(&raw).map_err(db)?));
        }
    }
    // 122 random bits from the OS: nobody can guess another visitor's id.
    Ok((uuid::Uuid::new_v4().simple().to_string(), Cart::default()))
}

/// POST /cart/{product_id}: put one product in the cart.
#[post("/cart/{product_id}")]
async fn add_to_cart(
    st: web::Data<AppState>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> ApiResult {
    let product_id = path.into_inner();
    if Product::find(product_id, &st.pool).await.map_err(db)?.is_none() {
        return Err(ApiError::NotFound);
    }
    let (id, mut cart) = load_cart(&st.cache, &req).await?;
    cart.product_ids.push(product_id);
    let raw = serde_json::to_string(&cart).map_err(db)?;
    st.cache
        .set(&format!("cart:{id}"), &raw, Some(CART_TTL))
        .await
        .map_err(db)?;
    let cookie = Cookie::build(CART_COOKIE, id)
        .path("/")
        .http_only(true)
        .secure(true)
        .same_site(SameSite::Lax)
        .finish();
    Ok(HttpResponse::Ok().cookie(cookie).json(cart))
}

/// GET /cart: what is in the cart.
#[get("/cart")]
async fn show_cart(st: web::Data<AppState>, req: HttpRequest) -> ApiResult {
    let (_, cart) = load_cart(&st.cache, &req).await?;
    Ok(HttpResponse::Ok().json(cart))
}
```

This is fine for a cart. It is **not** enough for logins. A login session also
needs a new id after login, CSRF protection and a way to log out everywhere.
Rustango's axum [sessions](auth-sessions.md) do all of that for you.

`.secure(true)` means: send this cookie over HTTPS only. Most browsers and curl
make an exception for your own computer (`localhost`), so you can still try it
there. Safari does not: test with another browser, or behind HTTPS.

## Step 6: main and migrations

`main` does three things, in this order: pool settings, then the pool, then
the server. The same binary also runs migrations when you call it with
`manage`.

```rust
use std::path::Path;

use actix_web::{App, HttpServer};
use rustango::sql::{configure_pools, PoolTuning};

#[actix_web::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Pool settings, before any pool exists (Step 3).
    let mut tuning = PoolTuning::default();
    tuning.max_connections = Some(16);
    configure_pools(tuning);

    // `cargo run -- manage dbmigrate apply` and friends.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("manage") {
        return manage(&args[1..]).await;
    }

    // 2. One pool for the whole app.
    let pool = Pool::connect(&std::env::var("DATABASE_URL")?).await?;
    let cache = DatabaseCache::new(pool.clone(), "shop_cache");
    cache.ensure_table().await?; // creates the cache table if it is missing
    let state = web::Data::new(AppState { pool, cache });

    // 3. The server. This closure runs once per worker thread,
    //    so it only clones the handle. Never open a pool in here.
    HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .service(list_products)
            .service(create_product)
            .service(add_to_cart)
            .service(show_cart)
    })
    .bind(("127.0.0.1", 8080))?
    .run()
    .await?;
    Ok(())
}

/// Rustango's migration commands, without `manage::Cli`.
async fn manage(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let dir = Path::new("migrations");
    // Commands that need no database, such as `--help`.
    if let Some(done) = rustango::manage::migrate::run_pool_free(args, dir, &mut std::io::stdout()) {
        return Ok(done?);
    }
    let pool = Pool::connect(&std::env::var("DATABASE_URL")?).await?;
    rustango::manage::migrate::run(&pool, dir, args.to_vec()).await?;
    Ok(())
}
```

Why one pool for all workers? actix-web starts one worker thread per CPU core,
and calls the `HttpServer::new` closure once in each. A pool opened in there
would give you one taxi rank per worker: 8 workers × 16 connections = 128
connections, and your database may allow only 100.

Want migrations inside the binary instead, with no `migrations/` folder on the
server? Use `embed_migrations!` and `migrate_embedded_v2`: see
[Embedding](migrations-v2.md#embedding).

## Run it

Start with SQLite, the easiest database to try. Switch the feature in
`Cargo.toml` to `"sqlite"`, then:

```bash
export DATABASE_URL="sqlite://shop.db?mode=rwc"

cargo run -- manage dbmigrate make     # writes the first migration from your model
cargo run -- manage dbmigrate apply    # creates the products table
cargo run -- manage dbmigrate status   # shows what is applied

cargo run --release                    # starts the shop on 127.0.0.1:8080
```

In another terminal:

```bash
curl -X POST localhost:8080/products \
  -H 'content-type: application/json' \
  -d '{"name": "Teapot", "price_cents": 1999}'
# {"id":1,"name":"Teapot","price_cents":1999,"created_at":"..."}

curl localhost:8080/products
# [{"id":1,"name":"Teapot",...}]

curl -c jar.txt -b jar.txt -X POST localhost:8080/cart/1
curl -c jar.txt -b jar.txt localhost:8080/cart
# {"product_ids":[1]}
```

`-c` and `-b` make curl keep the cookie, the way a browser would. Without them,
every request is a new visitor with an empty cart. (Very fair, but not very
good for sales.)

For PostgreSQL or MySQL, change the feature and the URL. Nothing else changes.

<!-- measured-version -->
## Measured numbers

These numbers come from one benchmark run, measured on version 0.97.1 on
2026-12-19. Machine: Apple M3 Pro, 4 worker threads, a pool of 16, the load
tool on the same machine. They will move a little from release to release.
Full tables are on the [Benchmarks](benchmarks.md) page.

| | actix-web | axum (`Cli`) |
|---|--:|--:|
| Requests per second, database endpoints (PostgreSQL and MySQL) | same | same |
| CPU per request, plain text, 64 clients | about 22 % less | baseline |
| Memory allocations per request, one-row read | 41 | 119 |
| Memory (RSS), one-row read on PostgreSQL | 16 MiB | 23 MiB |

- The ORM part costs the same on both. The difference is the HTTP stack and
  the layers `Cli` adds.
- The hand-made session above was about 1.5 times faster than Rustango's axum
  session. That is not actix-web being faster. It reads 2 rows per request,
  and Rustango's session reads 3, because it also checks whether the user's
  sessions were revoked. Less work is faster, and also less safe.
- An actix-web app that skipped `configure_pools` ran the SQLite list endpoint
  7 to 10 times slower. This is the lock from [Step 3](#step-3-pool-settings-come-first).

## See also

- [Making Rustango fast on axum](speed-tuning.md): mimalloc, pool size, workers.
- [Database tuning](database-tuning.md): every pool setting.
- [The ORM](orm.md): queries, filters, transactions.
- [Migrations engine v2](migrations-v2.md): all the `dbmigrate` verbs.
- [Caching](caching.md): `DatabaseCache` and the other cache backends.
