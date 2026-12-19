# Rustango con actix-web

El servidor web de Rustango está hecho sobre axum. Pero la parte de base de
datos de Rustango no necesita axum para nada. Puede usar el ORM, el pool, la
caché y las migraciones desde una aplicación [actix-web](https://actix.rs).

Esta página construye una tienda pequeña sobre actix-web, paso a paso. Al
final tiene una aplicación que funciona: una lista de productos, un endpoint
para crear productos, un carrito guardado en una sesión y migraciones.

> **¿Un término nuevo?** *pool*, *migración*, *handler*, *sesión*: vea el
> [glosario](glossary.md).

## Tabla de contenidos

- [¿Debería usar actix-web?](#debería-usar-actix-web)
- [Qué funciona y qué no](#qué-funciona-y-qué-no)
- [Paso 1: Cargo.toml](#paso-1-cargotoml)
- [Paso 2: el modelo](#paso-2-el-modelo)
- [Paso 3: primero los ajustes del pool](#paso-3-primero-los-ajustes-del-pool)
- [Paso 4: handlers para listar y crear](#paso-4-handlers-para-listar-y-crear)
- [Paso 5: una sesión pequeña sobre la caché en base de datos](#paso-5-una-sesión-pequeña-sobre-la-caché-en-base-de-datos)
- [Paso 6: main y las migraciones](#paso-6-main-y-las-migraciones)
- [Ejecutarlo](#ejecutarlo)
- [Cifras medidas](#cifras-medidas)
- [Vea también](#vea-también)

---

## ¿Debería usar actix-web?

Respuesta corta: use axum, salvo que tenga un motivo para no hacerlo.

**La velocidad no es un motivo.** Rustango sobre actix-web atiende las mismas
peticiones por segundo que Rustango sobre axum. La mayoría de los endpoints
reales esperan a la base de datos. A la base de datos le da igual qué
framework web envía la consulta. Es como dos furgonetas en el mismo atasco: el
motor más potente no ayuda.

actix-web usa un poco menos de CPU y de memoria por petición. Su pila HTTP es
más pequeña y no ejecuta ninguna de las capas de seguridad de Rustango
(cabeceras de seguridad, formato de error, protección contra panics, etc.).
Así que parte de ese ahorro es trabajo que tendría que volver a añadir a mano.

**Buenos motivos para elegir actix-web:**

- Ya tiene una aplicación actix-web y quiere un ORM mejor dentro.
- Su equipo conoce bien actix-web.
- Solo quiere el ORM y las migraciones, no un framework completo.

**Buenos motivos para quedarse en axum:** quiere el admin, sesiones y login
listos, multi-tenancy, la línea de comandos `manage` o los valores seguros por
defecto. Nada de eso funciona en actix-web.

## Qué funciona y qué no

**Funciona en actix-web** (sin nada de axum en su build):

| Parte | Notas |
|---|---|
| El ORM | `#[derive(Model)]`, `find`, `objects().where_(..).order_by(..).limit(..).fetch(..)`, `save`, transacciones. Vea [El ORM](orm.md). |
| `rustango::sql::Pool` | Un solo pool, compartido por todos los workers de actix. |
| `DatabaseCache` | Una caché clave/valor en una tabla de la base de datos. Feature `cache`. Vea [Caché](caching.md). |
| Migraciones | `rustango::manage::migrate::run` le da `dbmigrate make`, `dbmigrate apply`, `dbmigrate status` y los demás comandos. Vea [Motor de migraciones v2](migrations-v2.md). |
| Las tres bases de datos | PostgreSQL, MySQL y SQLite. |

**Solo axum** (no funciona en actix-web):

| Parte | Qué hacer en su lugar |
|---|---|
| `manage::Cli` y `#[rustango::main]` | Usar `#[actix_web::main]` y llamar a `manage::migrate::run` usted mismo ([Paso 6](#paso-6-main-y-las-migraciones)). |
| El admin | Sin sustituto. |
| `SessionLayer`, `CurrentSession`, flujos de login | Construir una sesión pequeña usted mismo ([Paso 5](#paso-5-una-sesión-pequeña-sobre-la-caché-en-base-de-datos)). |
| `rustango::http::Json`, `ShortcutError` | Usar `web::Json` de actix y su propio tipo de error. |
| Extractores de tenancy | Sin sustituto. |
| Middleware: cabeceras de seguridad, CSRF, formato de error, log de acceso | Usar middleware de actix, o escribir el suyo. |

## Paso 1: Cargo.toml

La clave es `default-features = false`. Las features por defecto de Rustango
incluyen el servidor web. Desactívelas y luego elija una base de datos y la
caché.

```toml
[package]
name = "shop"
version = "0.1.0"
edition = "2021"

[dependencies]
# Pick one or more: "postgres", "mysql", "sqlite". "cache" gives DatabaseCache.
rustango = { version = "0.97", default-features = false, features = ["postgres", "cache"] }
actix-web = { version = "4", default-features = false, features = ["macros", "cookies"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
chrono = { version = "0.4", default-features = false, features = ["serde", "clock"] }
uuid = { version = "1", features = ["v4"] }
```

¿Quiere comprobar que axum de verdad no está? Ejecute `cargo tree | grep axum`.
No imprime nada.

## Paso 2: el modelo

Un modelo es un struct de Rust ligado a una tabla. Un struct, una tabla. Todos
los fragmentos de esta página van en un solo archivo, `src/main.rs`, en este
orden.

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

`Auto<..>` significa «esto lo rellena la base de datos». El id viene de la
base de datos, y `created_at` se pone al guardar la fila por primera vez.

## Paso 3: primero los ajustes del pool

Un **pool** es un conjunto de conexiones abiertas a la base de datos que
comparten las peticiones. Piense en una parada de taxis: una petición toma un
taxi (una conexión), va a la base de datos y devuelve el taxi. Abrir una
conexión nueva es lento, así que el pool deja algunos taxis esperando.

En axum, `Cli` prepara el pool por usted. En actix-web lo hace usted, con una
sola llamada, **antes** del primer `Pool::connect`:

```rust
// The first lines of `main` (the whole `main` is in Step 6).
let mut tuning = rustango::sql::PoolTuning::default();
tuning.max_connections = Some(16); // the size of the taxi rank
rustango::sql::configure_pools(tuning);
```

¿Por qué primero? Por dos motivos.

1. **Cada pool lee estos ajustes al abrirse.** Un pool abierto antes usa los
   valores por defecto, y Rustango escribe un aviso en el log.
2. **En SQLite, esta llamada apaga las estadísticas de memoria de SQLite.**
   Encendidas, cada reserva de memoria de SQLite toma un candado compartido por
   todo el proceso. Un endpoint de lista con mucho uso pasa entonces casi todo
   su tiempo haciendo cola ante ese candado. Si ya hay un pool de SQLite
   abierto, la llamada ya no puede apagarlas.

Solo cuenta la primera llamada. Las variables de entorno como
`RUSTANGO_DB_MAX_CONNECTIONS` siguen ganando a los valores que pase, así que
puede cambiar el tamaño al desplegar. Todos los ajustes están en
[Ajuste de la base de datos](database-tuning.md#los-parámetros).

## Paso 4: handlers para listar y crear

Primero, un tipo de error. actix-web lo convierte en una respuesta HTTP.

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

Una aplicación real debería registrar el error en el log y enviar un mensaje
corto, no el texto de la base de datos. Aquí lo dejamos corto.

Ahora el estado compartido y dos handlers. `AppState` guarda el pool y la
caché. actix-web da a cada handler una referencia a él mediante `web::Data`.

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

`save` ve que `id` aún no tiene valor, así que inserta una fila nueva. Después
de la llamada, `product.id` y `product.created_at` tienen los valores que eligió
la base de datos.

## Paso 5: una sesión pequeña sobre la caché en base de datos

Una **sesión** es la forma en que un servidor recuerda a un visitante entre
peticiones. El navegador guarda un id aleatorio en una cookie. El servidor
guarda los datos bajo ese id. Como en un guardarropa: usted tiene el tique,
ellos tienen el abrigo.

Las sesiones listas de Rustango son solo para axum. Pero una sesión pequeña
sobre `DatabaseCache` se construye rápido. Aquí guarda un carrito de compra.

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

Esto basta para un carrito. **No** basta para un login. Una sesión de login
necesita además un id nuevo después del login, protección CSRF, una forma de
cerrar sesión en todas partes y `.secure(true)` en la cookie detrás de HTTPS.
Las [sesiones](auth-sessions.md) de Rustango en axum hacen todo eso por usted.

## Paso 6: main y las migraciones

`main` hace tres cosas, en este orden: los ajustes del pool, luego el pool,
luego el servidor. El mismo binario también ejecuta las migraciones cuando lo
llama con `manage`.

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

¿Por qué un solo pool para todos los workers? actix-web arranca un thread
worker por núcleo de CPU y llama a la closure de `HttpServer::new` una vez en
cada uno. Un pool abierto ahí dentro le daría una parada de taxis por worker:
8 workers × 16 conexiones = 128 conexiones, y quizá su base de datos solo
permite 100.

¿Prefiere meter las migraciones en el binario, sin carpeta `migrations/` en el
servidor? Use `embed_migrations!` y `migrate_embedded_v2`: vea
[Embeber](migrations-v2.md#embeber).

## Ejecutarlo

Empiece con SQLite, la base de datos más fácil para probar. Cambie la feature
de `Cargo.toml` a `"sqlite"` y luego:

```bash
export DATABASE_URL="sqlite://shop.db?mode=rwc"

cargo run -- manage dbmigrate make     # writes the first migration from your model
cargo run -- manage dbmigrate apply    # creates the products table
cargo run -- manage dbmigrate status   # shows what is applied

cargo run --release                    # starts the shop on 127.0.0.1:8080
```

En otra terminal:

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

`-c` y `-b` hacen que curl guarde la cookie, como un navegador. Sin ellos, cada
petición es un visitante nuevo con el carrito vacío. (Muy justo, pero malo
para las ventas.)

Para PostgreSQL o MySQL, cambie la feature y la URL. Nada más cambia.

<!-- measured-version -->
## Cifras medidas

Estas cifras vienen de una sola ejecución del benchmark, medida con la versión
0.97.1 el 2026-12-19. Máquina: Apple M3 Pro, 4 threads workers, un pool de 16,
la herramienta de carga en la misma máquina. Cambian un poco de una versión a
otra. Las tablas completas están en la página [Benchmarks](benchmarks.md).

| | actix-web | axum (`Cli`) |
|---|--:|--:|
| Peticiones por segundo, endpoints con base de datos (PostgreSQL y MySQL) | igual | igual |
| CPU por petición, texto plano, 64 clientes | un 22 % menos, más o menos | referencia |
| Reservas de memoria por petición, leer una fila | 41 | 119 |
| Memoria (RSS), leer una fila en PostgreSQL | 16 MiB | 23 MiB |

- La parte del ORM cuesta lo mismo en los dos. La diferencia es la pila HTTP y
  las capas que añade `Cli`.
- La sesión hecha a mano de arriba fue unas 1,5 veces más rápida que la sesión
  de Rustango en axum. No es que actix-web sea más rápido. Lee 2 filas por
  petición, y la sesión de Rustango lee 3, porque además comprueba si las
  sesiones del usuario se revocaron. Menos trabajo es más rápido, y también
  menos seguro.
- Una aplicación actix-web que se saltaba `configure_pools` servía el endpoint
  de lista de SQLite de 7 a 10 veces más lento. Es el candado del
  [Paso 3](#paso-3-primero-los-ajustes-del-pool).

## Vea también

- [Hacer Rustango rápido en axum](speed-tuning.md): mimalloc, tamaño del pool, workers.
- [Ajuste de la base de datos](database-tuning.md): todos los ajustes del pool.
- [El ORM](orm.md): consultas, filtros, transacciones.
- [Motor de migraciones v2](migrations-v2.md): todos los comandos `dbmigrate`.
- [Caché](caching.md): `DatabaseCache` y los demás backends de caché.
