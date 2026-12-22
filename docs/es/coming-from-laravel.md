# Si vienes de Laravel

Conoces Laravel. Esta página asocia cada idea de Laravel con la de Rustango, con un ejemplo corto. Es un mapa, no un tutorial: cada fila enlaza a la guía que cuenta todo. Para una comparación más larga de modelos, consultas, validación, REST, jobs y despliegue, lee [Por qué Rustango](why-rustango.md#la-ergonomía-lado-a-lado).

> **¿Un término nuevo?** *handler*, *extractor*, *tenant*, *codename* — mira el [glosario](glossary.md).

## Tabla de contenidos

- [Rutas y controladores](#rutas-y-controladores)
- [Eloquent y el ORM](#eloquent-y-el-orm)
- [Migraciones](#migraciones)
- [Artisan](#artisan)
- [Blade y vistas](#blade-y-vistas)
- [Middleware](#middleware)
- [Validación y formularios](#validación-y-formularios)
- [Auth, guards y policies](#auth-guards-y-policies)
- [Colas, jobs y el planificador](#colas-jobs-y-el-planificador)
- [Correo, almacenamiento y caché](#correo-almacenamiento-y-caché)
- [Configuración y .env](#configuración-y-env)
- [Tests](#tests)
- [Despliegue](#despliegue)
- [Lo que funciona distinto](#lo-que-funciona-distinto)

---

## Rutas y controladores

| Laravel | Rustango |
|---|---|
| `routes/web.php`, `Route::get(...)` | Un `Router` de axum con `.route("/posts/{id}", get(show))` |
| Un método de controlador | Una función async, un *handler*. Sus argumentos son *extractores* (`State`, `Path`, `Json`) |
| `Route::resource('posts', ...)` | Un [`ViewSet`](viewsets.md) para JSON, las [vistas de plantilla](html-views.md) para HTML |
| Rutas con nombre, `route('post.show', $id)` | `register_url!` y `reverse` ([nombres de URL](urls.md)) |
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

No hay un archivo de rutas que el framework lea por ti. Construyes el `Router` en Rust y se lo pasas a `Cli::new().api(...)`. Un handler es una función normal, así que puedes llamarla desde un test.

## Eloquent y el ORM

Un modelo es un struct con `#[derive(Model)]`. El struct es el esquema: no hay lista `$fillable` ni array `$casts`, porque cada campo ya tiene un tipo de Rust. Mira [Modelos](models.md) y el [recetario del ORM](orm.md).

Rustango también tiene los atajos al estilo Eloquent. Vienen de `use rustango::prelude::*;` (los traits `ModelShortcuts`, `PkShortcuts` y `SoftDeleteShortcuts`) y reciben el pool como último argumento:

| Laravel | Rustango |
|---|---|
| `Post::all()` | `Post::all(&pool)` |
| `Post::find(1)` | `Post::find(1, &pool)`, un `Option` |
| `Post::findOrFail(1)` | `Post::find_or_fail(1, &pool)` |
| `Post::first()` / `latest('created_at')->first()` | `Post::first(&pool)` / `Post::latest("created_at", &pool)` |
| `Post::count()` / `exists()` | `Post::count(&pool)` / `Post::exists(&pool)` |
| `Post::pluck('title')` | `Post::pluck::<String>("title", &pool)` |
| `Post::paginate(15)` | `Post::paginate(page, 15, &pool)`, las filas y el total |
| `Post::chunk(100, fn)` | `Post::chunk(100, &pool, \|rows\| async move { Ok(()) })` |
| `$post->increment('views')` | `post.increment("views", 1, &pool)` |
| `$post->replicate()` | `post.replicate()` |
| `$post->fresh()` / `refresh()` | `post.fresh(&pool)` / `post.refresh_from_db(&pool)` |
| `firstOrCreate`, `updateOrCreate` | `get_or_create`, `first_or_create`, `update_or_create` en una consulta |
| `upsert` | `post.upsert_on(&pool)`, `Post::bulk_upsert(..)` |
| `SoftDeletes` | Una columna `deleted_at`; `soft_delete`, `restore`, `force_delete`, `with_trashed`, `only_trashed` |
| `DB::transaction(fn)` | `atomic(&pool, ..)` ([Transacciones](transactions.md)) |

Los filtros y la carga anticipada usan columnas tipadas:

```rust
let posts = Post::objects()
    .where_(Post::status.eq("published"))
    .select_related(Post::author)
    .order_by(Post::created_at.desc())
    .limit(10)
    .fetch(&pool)
    .await?;
```

Un nombre de columna incorrecto no compila. Una relación nunca se carga sola: `post.author.value()` es `None` hasta que la cargas con `select_related`, así que no hay un N+1 oculto.

## Migraciones

| Laravel | Rustango |
|---|---|
| Un archivo de migración que escribes a mano | `manage dbmigrate make`: el archivo se genera a partir de la diferencia de los modelos |
| `php artisan migrate` | `manage dbmigrate apply` (motor v2) |
| `php artisan migrate:rollback` | `manage dbmigrate down` |
| `php artisan migrate:status` | `manage dbmigrate status` |
| `php artisan db:seed` | `Cli::seed(hook)`, que se ejecuta en cada arranque de `runserver` |

El motor v2 es el motor actual: escribe la migración a partir de tus modelos, la comprueba y rechaza los pasos inseguros, como borrar una tabla a la que otras tablas hacen referencia. Mira [Migraciones (motor v2)](migrations-v2.md). Los verbos antiguos `makemigrations` / `migrate` son del motor v1; mira [Migraciones](migrations.md) y [Pasar al motor v2](migrations-v2-switch.md).

## Artisan

Tu binario es la línea de comandos. `Cli::new()...run()` en `src/main.rs` te da `manage <verbo>`:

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
| `artisan tinker` | Ninguno. Escribe un test o un pequeño verbo de `manage` |

Todos los verbos están en la [referencia de `manage`](manage.md).

## Blade y vistas

Las plantillas usan [Tera](https://keats.github.io/tera/), un motor al estilo Jinja: `{{ title }}`, `{% for post in object_list %}`, `{% extends "base.html" %}`. La salida se escapa cuando cargas las plantillas con `html_tera_from_glob`. Las [vistas de plantilla](html-views.md) (`ListView`, `DetailView`, `CreateView`, `UpdateView`, `DeleteView`) se encargan de la paginación, el filtrado y los formularios de un modelo:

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

En una plantilla, `{{ url(name='post-detail', id=post.id) }}` es el ayudante `route()`. No hay componentes Blade ni directivas `@can`; usa una macro de Tera o un include.

## Middleware

Un middleware es una capa de tower. Se añade con `router.layer(..)`. Para el código de la aplicación, la forma más corta es `from_fn`:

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
| Grupos de middleware, `web` / `api` | El orden de las llamadas `.layer(..)`; la última añadida se ejecuta primero |
| `throttle`, `cors`, `TrustHosts`, `VerifyCsrfToken` | Capas incluidas: límite de peticiones, CORS, validación del host, CSRF, cabeceras de seguridad |

Mira [Middleware](middleware.md) para el catálogo y las reglas de orden.

## Validación y formularios

| Laravel | Rustango |
|---|---|
| Un Form Request con `rules()` | Un struct con `#[derive(Serializer)]`; un cuerpo malo da un `422` |
| `'title' => 'min:3'` | `#[serializer(validate = "title_min_3")]` llama a una función normal |
| `$request->validated()` | El struct deserializado: ya tiene los tipos correctos |
| `php artisan make:request` | `manage make:serializer` / `make:form` |

El [ejemplo de serializador](why-rustango.md#cuerpos-de-petición-y-validación) muestra todo junto. Las reglas son código Rust, no cadenas: un error al escribir el nombre de una regla es un error de compilación. Mira [Serializadores](serializers.md).

## Auth, guards y policies

| Laravel | Rustango |
|---|---|
| Middleware `auth` | `login_required("/login")`, o `login_required_or_401()` para una API |
| Middleware `can:` / `Gate` | `permission_required("/login", "posts.change")`, o la forma `_or_403` para una API |
| Una clase Policy | Codenames de permiso que pertenecen a roles; `permissions_for_model::<Post>()` en un ViewSet |
| Guards (`session`, `sanctum`) | Sesiones, JWT, claves de API y HMAC: [Sesiones](auth-sessions.md), [JWT](auth-jwt.md), [claves de API](auth-api-keys.md) |

```rust
use axum::{routing::get, Router};
use rustango::auth::decorators::login_required;

let app = Router::new()
    .route("/dashboard", get(dash))
    .layer(login_required("/login"));   // anonymous → 302 /login?next=...
```

Estos gates necesitan la feature `tenancy`.

Una policy es código; un codename es un dato que puedes cambiar en tiempo de ejecución desde el admin. Una regla por fila como «solo el autor puede editar» necesita un gancho de permiso de objeto. Mira [Decoradores de acceso](auth-decorators.md) y [Seguridad](security.md).

## Colas, jobs y el planificador

| Laravel | Rustango |
|---|---|
| Una clase de job con `handle()` | Un struct que implementa `Job`, con `async fn run` |
| `PostJob::dispatch($data)` | `queue.dispatch(&WelcomeEmail { to })` |
| `queue:work` bajo Supervisor | `manage run-workers`, o los mismos workers dentro de `runserver` |
| `Schedule::call(...)->hourly()` | `Scheduler::new()` y `s.every("name", period, \|\| async { prune().await })` |
| Tabla de jobs fallidos, `tries` | Reintentos con backoff y un `MAX_ATTEMPTS` por job |

El job, la cola y el planificador se conectan en `Cli`, como en [Por qué Rustango](why-rustango.md#un-job-en-cola-y-el-planificador). El planificador solo tiene `every(period)`; no hay expresiones cron. Mira [Jobs en segundo plano](jobs.md).

## Correo, almacenamiento y caché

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

El backend (por ejemplo SMTP o un archivo para el correo, disco local o S3 para el almacenamiento) es un ajuste, no código. Mira [Correo](email.md), [Archivos](files.md) y [Caché](caching.md).

## Configuración y .env

| Laravel | Rustango |
|---|---|
| `config/*.php` | `config/default.toml`, más `config/<tier>_settings.toml` para un nivel como `prod` |
| `.env` y `env('X')` | `.env` se carga al arrancar; cualquier ajuste se puede fijar como `RUSTANGO__SECTION__KEY` |
| `config('mail.host')` | Un struct `Settings` tipado, leído una vez al arrancar |

Los secretos quedan fuera de git: pon `RUSTANGO__MAIL__SMTP_PASSWORD` en `.env` o en el almacén de secretos de tu proveedor. Mira [Primeros pasos](getting-started.md) y [Seguridad](security.md).

## Tests

| Laravel | Rustango |
|---|---|
| `$this->get('/ping')->assertOk()` | `client.get("/ping").send().await` y `assert_eq!(res.status, 200)` |
| `RefreshDatabase` / `DatabaseTransactions` | `with_rollback!(&pool, \|tx\| { .. })`: las escrituras del test se deshacen |
| Pest / PHPUnit | `cargo test`, o `cargo nextest run` |

```rust
use rustango::testkit::client::TestClient;

let client = TestClient::new(app());
let res = client.get("/ping").send().await;
assert_eq!(res.status, 200);
```

`TestClient` ejecuta el router en el mismo proceso, a través de tu middleware y tus handlers reales, sin socket. Mira [Testing](testing.md).

## Despliegue

| Laravel | Rustango |
|---|---|
| PHP, PHP-FPM, Nginx, Composer en el servidor | Un binario de `cargo build --release` |
| `php artisan optimize` | Nada que precalentar |
| Supervisor para los workers de cola | El mismo binario: `run-workers` |
| `php artisan down` / `up` | Tu balanceador de carga u orquestador |

Copia el binario, fija el entorno, ejecuta `manage dbmigrate apply` y arráncalo. El mismo binario es el servidor web, el worker y la línea de comandos. Mira [Desplegar en Kubernetes](deploying-kubernetes.md).

## Lo que funciona distinto

- **Los tipos hacen la comprobación.** Un campo tiene un tipo de Rust, una columna es un valor tipado, un cuerpo de petición es un struct. Casi todo lo que Laravel comprueba cuando llega una petición, Rustango lo comprueba al compilar.
- **Errores al compilar, no al ejecutar.** Una columna mala, un tipo de argumento incorrecto o un `await` olvidado detiene la compilación. El precio es un ciclo de editar y ejecutar más lento: esperas al compilador, no a una recarga.
- **Sin magia en tiempo de ejecución.** No hay facades, ni `__call`, ni eventos de modelo que se disparen solos, ni carga perezosa de relaciones. Si una consulta se ejecuta, la encuentras en el código. Guardar un modelo no envía solo una señal `post_save`; la envías tú.
- **Pasa el pool.** No hay una conexión global a la base de datos. Las consultas reciben un `&Pool` (o una transacción), así que qué base de datos y qué tenant se usa siempre se ve en la llamada.
- **La multi-tenencia es parte del framework.** Un esquema o una base de datos por tenant, permisos por tenant y jobs por tenant vienen incluidos, no son un paquete. Mira [Multi-tenencia](tenancy.md).
- **Donde Laravel va por delante.** El ecosistema es mucho mayor, no hay `tinker`, y el planificador es más simple. Mira [Por qué Rustango](why-rustango.md#donde-laravel-va-por-delante).
