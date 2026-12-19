# Por qué Rustango: una comparación honesta

Rustango es un framework web para Rust que trae todo lo necesario: declaras un modelo una vez y obtienes un ORM, migraciones, un admin, una API REST y multi-tenancy. Esta página explica en qué es bueno, cómo se compara con los frameworks que se suelen elegir, los números de los benchmarks y cuándo te conviene elegir otra cosa.

## En resumen

- **Elige Rustango** si quieres la productividad de un framework completo con la velocidad, el bajo consumo de memoria y las comprobaciones en compilación de Rust, y un solo binario que desplegar.
- **Elige otra cosa** si tu equipo no escribe Rust, si hoy necesitas un ecosistema enorme de paquetes o si quieres un framework con diez años de uso en producción.

## Qué incluye

| Área | Rustango |
|---|---|
| ORM | Un modelo, SQL correcto para PostgreSQL, MySQL 8+ y SQLite; relaciones, agregados, borrado lógico |
| Migraciones | Generadas comparando tus modelos con la última instantánea, y luego aplicadas |
| Admin | Un admin generado automáticamente, con búsqueda, filtros, registro de auditoría y permisos |
| APIs | ViewSets y serializers para REST, con OpenAPI generado a partir de ellos |
| Autenticación | Sesiones, JWT, OAuth2 / OIDC, inicio de sesión único, claves de API, HMAC, TOTP, passkeys |
| Multi-tenancy | Un esquema por tenant (PostgreSQL) o una base de datos por tenant (las tres bases de datos) |
| Trabajo en segundo plano | Jobs, tareas programadas, señales, correo, almacenamiento de archivos |
| Seguridad | CSRF, límites de peticiones, freno a los intentos de inicio de sesión, cabeceras de seguridad, CORS, hosts permitidos |
| Agentes de IA | Un servidor MCP integrado |
| Herramientas | Un generador de proyectos, generadores de código y una sola línea de comandos `manage` |

Todo lo que va más allá del ORM es una feature de cargo, así que una API solo JSON compila sin el admin ni las plantillas.

## Comparación

| | Rustango | Django | Rails | Laravel | Loco | axum + sqlx |
|---|---|---|---|---|---|---|
| Lenguaje | Rust | Python | Ruby | PHP | Rust | Rust |
| ORM | Integrado | Integrado | Integrado | Integrado | SeaORM | Consultas a mano |
| Migraciones desde los modelos | Sí, por diferencia | Sí, por diferencia | Escritas con generadores | Escritas a mano | Escritas con generadores | A mano |
| Admin | Integrado | Integrado | Gems | Paquetes (Nova, Filament) | No | No |
| Capa de API REST | Integrada, con OpenAPI | Paquete (DRF) | Integrada (modo API) | Integrada | Integrada | A mano |
| Multi-tenancy | Integrado | Paquetes | Gems | Paquetes | No | A mano |
| Jobs en segundo plano | Integrados | API de tareas; worker con un paquete | Integrados | Integrados | Integrados | A mano |
| Errores en modelos y consultas | Detectados al compilar | En ejecución | En ejecución | En ejecución | Detectados al compilar | Detectados al compilar |
| Artefacto de despliegue | Un binario | App + entorno de Python | App + entorno de Ruby | App + entorno de PHP | Un binario | Un binario |
| Ecosistema | Pequeño y nuevo | Enorme | Enorme | Enorme | En crecimiento | Grande (crates de Rust) |

La lectura honesta: en funciones, Rustango juega en la misma liga que Django y Rails, no por encima. Gana en velocidad, memoria, seguridad en compilación y despliegue, y frente a las demás opciones en Rust gana en todo lo que trae de serie.

## La ergonomía, lado a lado

Muchos equipos conocen mejor Laravel, así que esta sección pone código de Laravel 13 junto a código de Rustango para las mismas tareas de cada día. El código de Laravel viene de la [documentación de Laravel 13](https://laravel.com/docs/13.x). Cada pareja es corta a propósito; las guías enlazadas cuentan el resto. ¿Vienes de Laravel? [Si vienes de Laravel](coming-from-laravel.md) asocia cada idea de Laravel con la de Rustango.

### Un modelo y su migración

**Laravel.** El modelo y la migración son dos archivos. Los mantiene de acuerdo a mano, y cada cambio posterior es una migración nueva que usted escribe.

```bash
php artisan make:model Post --migration
```

```php
// app/Models/Post.php
#[Fillable(['title', 'body', 'status', 'author_id'])]
class Post extends Model
{
    public function author(): BelongsTo
    {
        return $this->belongsTo(Author::class);
    }
}

// database/migrations/xxxx_create_posts_table.php
Schema::create('posts', function (Blueprint $table) {
    $table->id();
    $table->string('title');
    $table->text('body');
    $table->string('status')->default('draft');
    $table->foreignId('author_id')->constrained();
    $table->timestamps();
});
```

**Rustango.** El struct es el esquema. La migración se genera: Rustango compara los modelos con el último snapshot y escribe la diferencia.

```rust
use chrono::{DateTime, Utc};
use rustango::sql::ForeignKey;
use rustango::{Auto, Model};

#[derive(Model, Clone, Debug)]
#[rustango(table = "authors", display = "name")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
}

#[derive(Model, Clone, Debug)]
#[rustango(
    table = "posts",
    display = "title",
    admin(list_display = "id, title, status", search_fields = "title, body")
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: String,
    #[rustango(max_length = 20, default = "'draft'")]
    pub status: String,
    pub author: ForeignKey<Author>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

```bash
cargo run -- dbmigrate make    # writes the migration from the models
cargo run -- dbmigrate apply
```

Añada un campo más tarde y vuelva a ejecutar `dbmigrate make`: el cambio se convierte en la siguiente migración. El mismo struct también guía el admin (la línea `admin(...)`), los serializers y la API de más abajo. Vea [Modelos](models.md) y [Migraciones](migrations.md).

### Consultas, relaciones y carga anticipada

**Laravel.**

```php
$posts = Post::with('author')
    ->where('status', 'published')
    ->orderBy('created_at', 'desc')
    ->limit(10)
    ->get();

foreach ($posts as $post) {
    echo $post->author->name;
}
```

**Rustango.**

```rust
use rustango::prelude::*;

let posts = Post::objects()
    .where_(Post::status.eq("published"))
    .select_related(Post::author)
    .order_by(Post::created_at.desc())
    .limit(10)
    .fetch(&pool)
    .await?;

for post in &posts {
    // Loaded by the join above: no extra query per row.
    let author = post.author.value().unwrap();
    println!("{} by {}", post.title, author.name);
}
```

Las dos se leen casi igual. La diferencia es cuándo aparecen los errores:

- `Post::status` es una columna tipada. Una errata, un valor del tipo equivocado o una columna de otro modelo no compila. En Laravel, `'stauts'` solo falla cuando la consulta se ejecuta, como error de la base de datos.
- Sin `with('author')`, Laravel carga cada autor la primera vez que se usa: una consulta más por fila. `Model::preventLazyLoading()` lo convierte en un error. En Rustango una clave foránea nunca se carga sola: `value()` es `None` hasta que la carga con `select_related` o llama a `.get(&pool)`, así que cada consulta se ve en el código.

Vea la [guía del ORM](orm.md).

### Cuerpos de petición y validación

**Laravel.** Un Form Request guarda las reglas, como cadenas:

```php
// php artisan make:request StorePostRequest
public function rules(): array
{
    return [
        'title' => ['required', 'unique:posts', 'max:255'],
        'body' => ['required'],
    ];
}
```

**Rustango.** Un serializer es un struct tipado sobre el modelo:

```rust
use rustango::Serializer;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    #[serializer(validate = "title_min_3")]
    pub title: String,
    pub body: String,
    pub author: ForeignKey<Author>,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 {
            Err("at least 3 characters".into())
        } else {
            Ok(())
        }
    }
}
```

- Un cuerpo que no se puede leer en el struct, por ejemplo por un valor del tipo equivocado, se rechaza antes de que se ejecute su código.
- Los límites vienen del modelo. `max_length = 200` en `Post::title` se comprueba en la entrada, sin ninguna línea más.
- Los campos del serializer son toda la superficie de escritura. Una clave que no lista nunca se escribe, y con `strict_bodies(true)` (siguiente sección) es un error.

Los dos frameworks responden a una comprobación fallida con un `422`. Laravel envía `{"message": …, "errors": {field: [messages]}}`; Rustango envía:

```text
422 {"error":"validation_failed","message":"invalid input","status":422,
     "details":{"title":["at least 3 characters"]}}
```

Vea [Serializers](serializers.md).

### Un recurso REST

**Laravel.** Una ruta, un controlador de recurso con un método por acción que usted rellena, y un API resource para la salida:

```php
// php artisan make:controller PostController --model=Post --resource --requests
Route::apiResource('posts', PostController::class);

class PostResource extends JsonResource
{
    public function toArray(Request $request): array
    {
        return [
            'id' => $this->id,
            'title' => $this->title,
            'body' => $this->body,
        ];
    }
}
```

**Rustango.** Un ViewSet da los seis endpoints REST (list, retrieve, create, update, partial update, delete) con filtros, búsqueda y paginación:

```rust
use rustango::api::viewset::ViewSet;
use rustango::prelude::*;

let posts_api = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body", "author"])
    .serializer::<PostSerializer>()
    .filter_fields(&["status", "author"])
    .search_fields(&["title", "body"])
    .permissions_for_model::<Post>()
    .strict_bodies(true)
    .tenant_router("/api/posts");
```

Con `strict_bodies(true)`, una clave que la API no escribe es un `400`, en lugar de descartarse en silencio:

```text
400 {"error":"bad_request","message":"invalid input","status":400,
     "details":{"titel":["unknown or read-only field"]}}
```

Todos los errores que el framework responde por sí mismo usan esta única forma: 404, 405, 415, 422, 429, CSRF y los controles de autenticación. Con `[errors] format = "problem"` obtiene en su lugar los problem details de la RFC 7807. Un ViewSet solo acepta cuerpos JSON; cualquier otro `Content-Type` es un `415`. `#[derive(ViewSet)]` fija las opciones habituales como atributos. Vea [ViewSets](viewsets.md) y [Convenciones de la API](api-conventions.md#un-formato-de-error).

### Quién puede hacer qué

**Laravel.** Una clase de policy por modelo y una comprobación en la ruta:

```php
// php artisan make:policy PostPolicy --model=Post
class PostPolicy
{
    public function update(User $user, Post $post): bool
    {
        return $user->id === $post->author_id;
    }
}

Route::put('/post/{post}', function (Post $post) {
    // ...
})->can('update', 'post');
```

**Rustango.** Los permisos son datos. `permissions_for_model::<Post>()` en el ViewSet de arriba pide `posts.view` para leer, y `posts.add`, `posts.change` y `posts.delete` para escribir. Los codenames pertenecen a roles, y los roles se dan a los usuarios en el admin o con `grant_role_perm` y `assign_role`. Un ViewSet cuyas acciones de escritura no nombran ningún codename se niega a montarse, salvo que lo marque como `read_only` o `allow_anonymous`.

Donde Laravel es mejor: una policy es código sencillo junto al modelo, fácil de leer y de probar, y una regla por fila como «solo el autor puede editar» es una línea. En Rustango eso necesita un hook de permisos por objeto, y los codenames necesitan la feature `tenancy`.

### Un job en cola y el planificador

**Laravel.** Una clase de job, un proceso worker que Supervisor mantiene vivo y una entrada de cron para el planificador:

```php
// php artisan make:job ProcessPodcast
class ProcessPodcast implements ShouldQueue
{
    use Queueable;

    public function __construct(public Podcast $podcast) {}

    public function handle(AudioProcessor $processor): void
    {
        // Process uploaded podcast...
    }
}

ProcessPodcast::dispatch($podcast);

// routes/console.php
Schedule::job(new Heartbeat)->everyFiveMinutes();
```

```bash
php artisan queue:work
* * * * * cd /path-to-your-project && php artisan schedule:run >> /dev/null 2>&1
```

**Rustango.** Un job es un struct, y la cola y el planificador viven en el mismo binario:

```rust
use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobRegistry};
use rustango::scheduler::Scheduler;
use std::time::Duration;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct WelcomeEmail {
    pub to: String,
}

impl Job for WelcomeEmail {
    const NAME: &'static str = "welcome_email";

    async fn run(&self) -> Result<(), JobError> {
        tracing::info!(to = %self.to, "sending the welcome email");
        Ok(())
    }
}
```

```rust
rustango::manage::Cli::new()
    .jobs(|init| async move {
        let queue = DatabaseJobQueue::with_workers(init.pool().clone(), 4);
        queue.register::<WelcomeEmail>().await;
        Ok(queue)
    })
    .scheduler(|_init| {
        let s = Scheduler::new();
        s.every("cleanup", Duration::from_secs(3600), || async { /* ... */ });
        s
    })
    .run()
    .await
```

Un handler encola el job con una llamada:

```rust
let to = "ada@example.com".to_owned();
queue.dispatch(&WelcomeEmail { to }).await?;
```

`cargo run` sirve HTTP y ejecuta los workers y el planificador en un solo proceso. `cargo run -- run-workers` ejecuta solo los workers y el planificador, para un pod de workers aparte. No hay entrada de cron, y un solo proceso puede servir HTTP y ejecutar los jobs. La tabla de jobs funciona en PostgreSQL, MySQL y SQLite. Con multi-tenancy, `Cli::tenant_jobs` ejecuta en su lugar workers para cada tenant.

Donde Laravel es mejor: su planificador tiene expresiones cron y ayudas como `->daily()`; el de Rustango solo tiene `every(period)`. Laravel también puede pasar un modelo a un job y volver a cargarlo cuando el job se ejecuta; la carga de un job de Rustango es el JSON sencillo que usted pone en ella. Vea [Tareas en segundo plano](jobs.md).

### El admin

**Laravel.** No hay admin en el framework. Usted añade un paquete: [Nova](https://nova.laravel.com) (del equipo de Laravel, de pago, desde 99 $ para un proyecto) o [Filament](https://filamentphp.com) (código abierto).

**Rustango.** El admin viene incluido y activado por defecto. La línea `admin(...)` en `Post` de arriba fija sus columnas de lista y su búsqueda; el admin también tiene filtros, un registro de auditoría y permisos. Es una feature de cargo, así que una API solo JSON lo deja fuera. Nova y Filament son productos más antiguos, con más widgets y temas. Vea [Admin](admin.md).

### Multi-tenancy

**Laravel.** La documentación del framework no tiene un capítulo de multi-tenancy. Los equipos añaden un paquete, como [Tenancy for Laravel](https://tenancyforlaravel.com), que admite una base de datos compartida o una base de datos por tenant.

**Rustango.** La multi-tenancy forma parte del framework:

```bash
cargo rustango new shop --template tenant
cargo run -- create-tenant acme                                  # schema mode, on a Postgres registry
cargo run -- create-tenant initech --mode database --database-url "postgres://..."
```

Los modelos son tablas de tenant, salvo que digan `scope = "registry"`. Las migraciones se ejecutan para cada tenant, `tenant_router` sirve el tenant de la petición, y las sesiones, los tokens y las cachés quedan ligados al tenant. El modo esquema necesita PostgreSQL; el modo base de datos funciona en las tres bases de datos. Vea [Multi-tenancy](tenancy.md).

### Despliegue

**Laravel.** Un servidor con PHP 8.3 o más reciente y sus extensiones, un servidor web como Nginx delante de PHP-FPM, `php artisan optimize` al desplegar, workers de cola bajo Supervisor y la entrada de cron del planificador. O una plataforma gestionada como Laravel Cloud.

**Rustango.** Un solo binario:

```bash
cargo build --release
./target/release/myapp dbmigrate apply
./target/release/myapp            # HTTP, workers and scheduler
```

No hay runtime de PHP, ni servidor web, ni gestor de procesos para los workers que configurar. Entregue el binario con su carpeta `migrations/` y sus ajustes. Vea [Primeros pasos: desplegar](getting-started.md#paso-18-desplegar-a-producción) y [Desplegar en Kubernetes](deploying-kubernetes.md).

### Donde Laravel va por delante

- **Ecosistema.** Hay un paquete de Laravel para casi todo. Con Rustango lo escribirá usted mismo más a menudo, o usará un crate general de Rust.
- **Sin paso de compilación.** Cambie un archivo PHP y recargue la página. Rust vuelve a compilar el binario: minutos la primera vez, segundos para un cambio. Rustango no tiene recarga automática integrada.
- **Documentación y material de aprendizaje.** La documentación de Laravel es más grande y más antigua, y hay muchos más libros, cursos y respuestas en internet.
- **Starter kits de front-end.** Laravel tiene starter kits para React, Vue y Svelte con Inertia, y otro para Livewire. Rustango genera HTML con plantillas y no incluye un front-end de JavaScript.

## Por qué lo construimos así

Estas son las reglas detrás del diseño. Cada una es una función que puede usar hoy.

1. **Un modelo es la única fuente de verdad.** El struct define la tabla, la migración, el admin, los límites del serializer y los campos de la API. Cambia un solo sitio, y el resto sigue en el siguiente build y el siguiente `dbmigrate make`.
2. **Errores al compilar.** Las columnas tipadas, las claves foráneas tipadas y los derives convierten una errata en un campo, un tipo de valor equivocado o una columna de otro modelo en un error de build, no en un error en producción.
3. **Seguro y estricto por defecto.** Ante la duda, rechazar. Un ViewSet con escrituras abiertas no se monta, los cuerpos son solo JSON, `strict_bodies` rechaza las claves desconocidas, y un `5xx` no muestra su causa al cliente salvo que usted lo active.
4. **Baterías incluidas, cada una una feature de cargo.** El admin, los jobs, el planificador, la multi-tenancy, OAuth2, S3 y el resto vienen incluidos, pero cada uno es una feature. Solo compila lo que usa.
5. **Una sola manera de hacer cada cosa.** Un `Pool` para todas las bases de datos, un formato de error, una línea de comandos `manage`. Donde hay dos maneras (consultas estrictas y flexibles), la guía dice cuándo usar cada una.
6. **La multi-tenancy es de primera clase.** Los tenants son asunto del ORM, las migraciones, el admin, los jobs y las cachés, no un paquete encima. Un modelo dice si es compartido o por tenant.
7. **Cada base de datos a través de una abstracción.** PostgreSQL, MySQL y SQLite pasan por el mismo `sql::Pool` y las mismas llamadas al ORM. Su código no cambia cuando cambia la base de datos; solo el esquema por tenant necesita PostgreSQL.
8. **Velocidad sin SQL escrito a mano.** Las páginas hechas con el ORM se miden frente a sqlx escrito a mano y frente a Laravel for Rust, y aguantan el ritmo: vea los benchmarks de abajo.

## Benchmarks

### 0.97.0 frente a Laravel for Rust 0.4.0
<!-- measured-version -->

[Laravel for Rust](https://github.com/laravel/rust) es un framework web de Rust publicado por la organización Laravel; no es Laravel en PHP. El 16 y el 17 de diciembre de 2026 medimos Rustango 0.97.0 frente a Laravel for Rust 0.4.0 en endpoints JSON pequeños, sobre PostgreSQL 16, con 64 conexiones, 4 hilos de trabajo y un pool de 16 por app (peticiones por segundo, más es mejor):

| Endpoint | Rustango 0.97.0 | Laravel for Rust 0.4.0 |
|---|--:|--:|
| plaintext | 196 230 | 190 296 |
| json | 193 430 | 194 002 |
| db | 21 311 | 21 343 |
| queries | 1 158 | 1 113 |
| list | 17 200 | 17 492 |
| create | 16 273 | 16 173 |
| session | 7 210 | 6 713 |

Memoria bajo carga: 19–25 MiB para Rustango 0.97.0, 23–32 MiB para Laravel for Rust. En la mayoría de los endpoints los dos están igualados dentro del ruido de ±3 %; Rustango va por delante en `session`. El método, los endpoints y las cifras de MySQL y SQLite están en el [informe de benchmarks](benchmarks.md#0970-frente-a-laravel-for-rust-040).

### El benchmark del blog (0.60.x)

Cada app servía el mismo blog: 1 000 entradas, 10 000 comentarios, el mismo HTML comprobado byte a byte, 4 CPU, 16 conexiones a la base de datos y 50 conexiones simultáneas. El método completo, los límites y los perfiles están en el [informe de benchmarks](benchmarks.md). Las rondas se midieron por separado, así que cada tabla se queda dentro de una sola ronda.

**Ronda 2: apps compiladas** (peticiones por segundo, más es mejor):

| App | Índice | Detalle | Etiqueta | Índice, en caché | Memoria bajo carga |
|---|--:|--:|--:|--:|--:|
| Rustango · actix | **17 401** | **27 292** | 7 056 | **231 975** | **6.3 MiB** |
| Rustango · axum | 14 686 | 25 788 | **7 090** | 174 501 | 6.9 MiB |
| axum + sqlx | 14 140 | 22 842 | 6 467 | 198 669 | 7.6 MiB |
| actix + sqlx | 14 408 | 21 630 | 6 628 | 226 887 | 7.2 MiB |
| Rocket | 13 316 | 24 561 | 6 836 | 138 224 | 8.7 MiB |
| Loco | 10 290 | 15 635 | 5 604 | 153 243 | 12.0 MiB |
| Go (net/http + pgx) | 8 741 | 22 607 | 6 386 | 91 839 | 22.8 MiB |

Rustango, con su ORM, es el más rápido de los ocho en páginas sin caché, por delante de las consultas escritas a mano sobre sqlx.

**Ronda 1: entornos interpretados**, con Rustango de la misma medición (la 0.60.6, antes de las correcciones de la ronda 2):

| App | Índice sin caché, req/s | Índice en caché, req/s | Memoria bajo carga |
|---|--:|--:|--:|
| Rustango · actix | 6 341 | 200 167 | ~7 MiB |
| Laravel · Octane | 1 098 | 5 884 | 241 MiB |
| Python · gunicorn | 697 | 11 012 | 224 MiB |
| WordPress | 599 | 21 285 | 142 MiB |
| Laravel · php-fpm | 518 | 3 326 | 89 MiB |

## Las limitaciones, con honestidad

- **Go es más rápido en cálculo puro**, entre un 8 y un 17 % en la prueba de cálculo, y axum con sqlx a secas sirve el índice en caché más rápido que Rustango sobre axum (198 669 frente a 174 501 req/s).
- **Es joven.** Versión 0.x, con una superficie grande que todavía se está asentando. Las últimas versiones han añadido más que quitado, pero lee el changelog al actualizar.
- **El ecosistema es pequeño.** Django, Rails y Laravel tienen un paquete para casi todo; con Rustango lo escribirás tú más a menudo o recurrirás a un crate de Rust genérico.
- **Rust tiene curva de aprendizaje**, y los tiempos de compilación son reales: minutos para la primera compilación, segundos para un cambio.
- **Un esquema por tenant requiere PostgreSQL.** En MySQL y SQLite, cada tenant tiene su propia base de datos.
- **Los benchmarks tienen límites.** Un portátil, una VM de Docker, una carga de lectura renderizada en el servidor. Sin escrituras, sin flujos de inicio de sesión, sin lógica de negocio pesada. Tus números serán distintos.

## Para quién es

- Equipos a los que les gusta la forma de trabajar de Django o Rails, pero quieren la velocidad, la seguridad y la ligereza de Rust.
- Equipos de Rust cansados de montar la autenticación, el admin, las migraciones y la API en cada proyecto.
- Productos SaaS multi-tenant que quieren el multi-tenancy dentro del framework y no añadido después.

## Pruébalo

```bash
cargo install cargo-rustango
cargo rustango new myapp
cd myapp && cargo run
```

La [guía de inicio](getting-started.md) construye paso a paso un blog con admin, API JSON e inicio de sesión. Para sitios de contenido, [Rustango-CMS](https://cms.rustango.com) está construido encima.
