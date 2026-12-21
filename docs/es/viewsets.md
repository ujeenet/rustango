# ViewSets — APIs REST CRUD

> **Vídeo de demostración:** [Una API REST en 9 minutos](https://www.youtube.com/watch?v=hYv0H3bJNDs) (en inglés): un modelo, un serializer y un ViewSet, creación en lote, filtros, búsqueda, orden y páginas, actualizaciones parciales, errores JSON y escrituras protegidas por un token firmado.

Un ViewSet convierte un modelo en un recurso REST completo — endpoints para
**listar, crear, leer, actualizar y eliminar** registros — a partir de una sola
declaración. Tú describes el modelo y el contrato que quieres; el enrutado, la
paginación y la serialización los pone el framework.

> **¿Nuevo en las APIs REST?** Esta guía asume que sabes qué es un *endpoint*, un
> *verbo HTTP* (GET / POST / …) y una *petición y respuesta JSON*. Si algo de eso
> te resulta confuso, el [glosario](glossary.md#fundamentos-de-las-api-web) es una
> introducción de cinco minutos — léelo primero y luego vuelve aquí.

Empareja un ViewSet con un [serializador](serializers.md) — la pieza que da forma
a tu JSON — y protege **ambas direcciones** a la vez: el serializador formatea
cada **respuesta** (renombra, oculta, calcula o anida campos) *y* gobierna cada
**petición** (valida los datos entrantes e ignora silenciosamente los campos que
un cliente no debería poder establecer). La entrada rechazada regresa con una
forma fácil de leer — un objeto JSON indexado por nombre de campo. Todo
funciona igual en PostgreSQL, MySQL y SQLite.

Esta guía es ante todo un tutorial: **construimos una API REST de blog completa**
de principio a fin — scaffolding, modelos, un serializador, el ViewSet, los seis
endpoints CRUD, validación de entrada, filtrado/búsqueda/paginación y pruebas —
y luego el resto de la página es una referencia de cada perilla.

[![Un ViewSet de Rustango conectado a un serializador: un solo bloque #[viewset(serializer = …)] da salida JSON tipada y entrada validada en las seis rutas CRUD](../img/viewsets.png)](../img/viewsets.png)

> **Fuente:** `rustango::api::viewset` (`ViewSet`, `#[derive(ViewSet)]`, las opciones
> `#[viewset(...)]` + el builder `for_model`) — condicionado a `admin` **o** `tenancy`. Dentro, `.serializer::<S>()` requiere `serializer`, `tenant_router()` / `OwnedBy` requieren `tenancy`, y la acción QUERY requiere `admin`.
>
> **Versión ejecutable:** el blog construido aquí refleja el ejemplo probado y
> compilable [`getting_started_blog`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/getting_started_blog)
> (sus `Post` / `PostSerializer` / `PostViewSet`), y cada comportamiento está
> fijado por las propias pruebas en vivo del framework — `crates/rustango/tests/viewset_*.rs`
> (en particular `viewset_serializer_render_sqlite_live` y
> `viewset_serializer_input_sqlite_live`).

---

## Tabla de contenidos
- [Vistas de API vs vistas HTML](#vistas-de-api-vs-vistas-html) — ¿JSON para clientes o páginas HTML?
- [Construir una API REST de blog](#construir-una-api-rest-de-blog) — el recorrido completo
- [El matrimonio con el serializador: entrada + salida](#el-matrimonio-con-el-serializador-entrada--salida)
- [Las dos formas de definir un ViewSet](#las-dos-formas-de-definir-un-viewset)
- [Los endpoints CRUD](#los-endpoints-crud) · [Elegir cuáles exponer](#elegir-qué-operaciones-exponer)
- [Referencia de `#[viewset(...)]`](#referencia-del-atributo-viewset) · [Referencia del builder](#referencia-del-builder)
- [Filtrado, búsqueda y ordenación](#filtrado-búsqueda-y-ordenación) · [Paginación](#paginación)
- [Validación](#validación) · [Permisos y throttling](#permisos-y-throttling) · [Acciones personalizadas](#acciones-personalizadas-más-allá-de-crud)
- [Montaje](#montaje) · [Backends](#soporte-de-backends)

---

## Vistas de API vs vistas HTML

Antes del tutorial, una bifurcación en el camino. **Rustango** tiene dos formas
de convertir un modelo en endpoints, y un ViewSet es una de ellas:

- Un **ViewSet** (esta guía) es una **vista de API** — habla **JSON**, para
  frameworks de frontend, apps móviles y otros servicios.
- Una **vista de plantilla** ([vistas HTML](html-views.md)) es una **vista HTML** —
  renderiza **páginas del lado del servidor** a través de Tera, para navegadores
  y sitios renderizados en el servidor.

El mismo modelo por debajo; lo que difiere es qué sale y quién llama.

| | **Vista de API** — ViewSet (aquí) | **Vista HTML** — [vistas de plantilla](html-views.md) |
|---|---|---|
| Módulo | `rustango::api::viewset` | `rustango::templates::views` |
| Devuelve | **datos JSON** | una **página HTML renderizada en el servidor** |
| Diseñado para | SPAs, móvil, otros servicios | navegadores, sitios renderizados en el servidor, CRUD estilo admin |
| Un "crear" | `POST` JSON → `201` + el objeto | `POST` de un formulario → redirección `303` (Post/Redirect/Get) |
| Ante entrada inválida | `400` [`ApiError`](#formas-de-respuesta-de-error); errores del serializador `422`, campos en `details` | re-renderiza el formulario con los errores mostrados |
| Un "listar" es | un sobre JSON paginado | un bucle sobre filas en tu plantilla |
| Normalmente autenticado por | tokens / JWT / claves de API | cookies de sesión |

Elige por recurso — y puedes montar **ambos sobre el mismo modelo** (una API JSON
pública *y* páginas CRUD internas). El resto de esta guía es el lado JSON/API;
para el lado HTML consulta [Vistas HTML — páginas renderizadas en el servidor](html-views.md).

---

## Construir una API REST de blog

Construiremos un blog con dos modelos — `Author` y `Post` — y expondremos `Post`
como un recurso REST en `/api/posts` cuya forma JSON y validación están
gobernadas por un serializador. Al final podrás hacer `curl` a cada verbo CRUD y
ver cómo el serializador da forma a la salida y rechaza la entrada inválida.

Este recorrido asume un proyecto creado con `cargo rustango new myblog`
(consulta [Primeros pasos](getting-started.md) para la configuración del proyecto
y la base de datos). Cada paso es un comando o archivo real.

### Paso 1 — Crear la app del blog

Las apps son módulos de funcionalidad autocontenidos:

```bash
cargo run -- startapp blog
```

Eso escribe `src/blog/{mod,models,views,urls,tests}.rs` y conecta el módulo
dentro de `src/lib.rs` + el agregador `urls::api()`.

### Paso 2 — Definir los modelos

`src/blog/models.rs` — un `Author` y un `Post` (una clave foránea los enlaza):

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

### Paso 3 — Migrar

Genera y aplica la migración (motor v2; un proyecto MariaDB en el motor v1 ejecuta `makemigrations` + `migrate`):

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
```

### Paso 4 — Generar el serializador

El serializador define el contrato de petición/respuesta de la API.
Genera el esqueleto:

```bash
cargo run -- make:serializer PostSerializer --model Post
```

Luego complétalo. Este ejercita toda la superficie de entrada+salida — un
renombrado, un campo calculado de solo lectura, un campo de servidor de solo
lectura y un validador de campo:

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

El generador escribe `src/post_serializer.rs`: muévelo a `src/blog/post_serializer.rs`
y añade `pub mod post_serializer;` a `src/blog/mod.rs`.

Nota que solo escribimos un validador (`title_min_3`); los campos también
**heredan las restricciones del modelo** automáticamente — a `title` se le
verifica la longitud contra el `max_length = 200` del modelo, y una columna con
`choices`/`min`/`max` también se verificaría, todo devolviendo `422`s amigables
en la escritura. Añade los atributos de serializador `max_length` / `min_length` /
`min` / `max` para sobrescribir el límite de un campo. (Consulta la
[guía de serializadores](serializers.md#validación) para la historia completa de
validación.)

### Paso 5 — Generar el ViewSet y conectar el serializador

```bash
cargo run -- make:viewset PostViewSet --model Post
```

Edítalo para declarar el recurso y **conectar el serializador con el atributo
`serializer`** — esa única línea activa la salida *y* la entrada gobernadas por
el serializador:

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

El generador escribe `src/post_view_set.rs`, empieza como `read_only` e importa
`Post` desde `crate::blog::models`. Muévelo a `src/blog/post_view_set.rs`
como se muestra y añade `pub mod post_view_set;` a `src/blog/mod.rs`.

> `fields` es obligatorio: es la lista blanca de escritura, así que un body no
> puede fijar otra columna (por ejemplo `author_id`). Un serializador la restringe
> más; nunca la amplía.

### Paso 6 — Montar las rutas

`startapp` ya fusionó `blog::urls::api()` en `urls::api()`. Déjala como está: no
recibe pool. Genera en su lugar el compositor de la app que recibe el pool con
`cargo run -- make:api_routes blog`, y completa `src/blog/api_routes.rs`:

```rust
// src/blog/api_routes.rs
use axum::Router;
use rustango::sql::Pool;

pub fn api(pool: Pool) -> Router<()> {
    Router::new()
        .merge(crate::blog::post_view_set::PostViewSet::router("/posts", pool))
}
```

Añade `pub mod api_routes;` a `src/blog/mod.rs`. Luego móntalo en `src/main.rs`,
después de `.api(urls::api())`, donde el `Cli` le da el pool del servidor:
`.nest_with("/api", |pool| myblog::blog::api_routes::api(pool))`. El ViewSet
responde ahora en `/api/posts`. Anida el prefijo `/api` una sola vez: una ruta de
ViewSet que lo repita serviría `/api/api/posts`.

### Paso 7 — Ejecutarlo y probar cada endpoint

Los posts apuntan a un autor (`author_id` es una clave foránea), así que carga
uno primero. Guarda esto como `fixtures/authors.json`:

```json
[{"model": "Author", "pk": 1, "fields": {"name": "Ada", "email": "ada@example.com"}}]
```

```bash
cargo run -- loaddata fixtures/authors.json
cargo run            # listening on http://127.0.0.1:8080
```

**Crear** (`POST`). El serializador valida primero, luego escribe solo los campos
que acepta:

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
La respuesta tiene la forma del **serializador**: `body` regresó como `content`,
apareció el `summary` calculado, y `published_at` (de solo lectura, establecido
por el servidor) está presente.

**La validación rechaza la entrada inválida** con un `422` —
arreglos de mensajes indexados por campo bajo `details`:

```bash
curl -i -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"hi","content":"x","author_id":1}'
# HTTP/1.1 422 Unprocessable Entity
# {"error":"validation_failed","message":"invalid input","status":422,
#  "details":{"title":["title must be at least 3 characters"]}}
```

**Los campos de solo lectura / calculados que un cliente envía se ignoran** — no
pueden inyectar `published_at` ni `summary`:

```bash
curl -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"Sneaky","content":"x","author_id":1,"published_at":"1999-01-01T00:00:00Z","summary":"hax"}'
# → published_at is the server value, not 1999; summary is recomputed from body.
```

**Listar** (`GET`) — paginado, cada fila con la forma del serializador:

```bash
curl localhost:8080/api/posts
```
```json
{ "count": 1, "page": 1, "page_size": 20, "last_page": 1, "results": [ { "id": 1, "title": "Hello Rustango", … } ] }
```

**Recuperar / actualizar / actualización parcial / eliminar:**

```bash
curl localhost:8080/api/posts/1                       # retrieve  → 200
curl -X PUT   localhost:8080/api/posts/1 -H 'content-type: application/json' \
     -d '{"title":"Edited","content":"new body","status":"published","author_id":1}'   # full update → 200
curl -X PATCH localhost:8080/api/posts/1 -H 'content-type: application/json' \
     -d '{"title":"Just the title"}'                   # partial update → 200 (other fields untouched)
curl -X DELETE localhost:8080/api/posts/1              # destroy → 204
```

La validación de `PATCH` corre sobre lo que envías; los campos de solo lectura se
mantienen en su valor de servidor incluso si se envían.

### Paso 8 — Filtrar, buscar, ordenar, paginar

Todo en el endpoint de listado, sin código adicional (declaraste los campos en el
Paso 5):

```bash
curl 'localhost:8080/api/posts?status=published&author_id=1'      # filter
curl 'localhost:8080/api/posts?status__in=published,archived'     # lookup
curl 'localhost:8080/api/posts?search=rustango'                   # search title+body
curl 'localhost:8080/api/posts?ordering=title'                    # sort (asc)
curl 'localhost:8080/api/posts?page=2&page_size=10'               # paginate
```

### Paso 9 — Probarlo

El framework incluye un cliente de pruebas en proceso — haz aserciones sobre
respuestas HTTP reales sin arrancar un servidor:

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
    let _ = dotenvy::dotenv();
    // `Pool::connect` picks the backend from the URL scheme, so the
    // same test runs against sqlite, Postgres or MySQL.
    let pool = Pool::connect(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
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

Ese es un recurso REST completo y validado. El resto de esta página es la
referencia detrás de cada paso.

---

## El matrimonio con el serializador: entrada + salida

Conectar un serializador (vía `serializer = …` en el derive, o `.serializer::<S>()`
en el builder) cambia **ambas** direcciones. Funciona igual en PostgreSQL, MySQL
y SQLite.

### Salida — las respuestas se renderizan a través del serializador

Las respuestas de `list`, `retrieve`, `create` y `update` se producen mediante
`S::from_model(&row)`, de modo que las sobrescrituras del serializador dan forma
al JSON:

| Campo del serializador | Efecto en la respuesta |
|---|---|
| `#[serializer(source = "body")]` | la columna `body` se emite bajo el nombre del campo (p. ej. `content`) |
| `#[serializer(method = "fn")]` | aparece un campo calculado (a partir de `Self::fn(&model)`) |
| `#[serializer(read_only)]` | incluido en la salida |
| `#[serializer(write_only)]` | **omitido** de la salida |

### Filas relacionadas: `select_related` y `prefetch_related`

Un campo `nested` o `slug` necesita su fila FK, un campo `many` sus filas
hijas. Nómbralas en el builder y las respuestas de list, retrieve y las
escrituras las cargan:

```rust
let router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "author"])
    .serializer::<PostOut>()
    .select_related(&["author"])            // FK, unida en la misma consulta
    .prefetch_related(&["tags", "comments"]) // M2M / FK inversa, una consulta cada una
    .router("/api/posts", pool);
```

Una página cuesta las mismas consultas con 3 filas que con 100: la página, su
`count` y una por relación precargada. Un campo `many` se llena desde la relación
que nombra su nombre (o `source`); `prefetch_related_filtered("comments", qs)` lee
los hijos con tu propio `QuerySet` (filtrado, ordenado).

Las filas relacionadas se quedan dentro de los scopes de su propio modelo: un
padre borrado de forma lógica (soft delete) o una fila que oculta un scope de
queryset no se carga, así que su campo se renderiza con su valor por defecto (una
lista vacía en `many`). Una tabla relacionada con hook `"view"` hace fallar el
montaje, salvo con `skip_object_permissions()`. Los campos no cargados también
usan su valor por defecto; uno `nested(strict)` se renderiza `null`.

### Un serializador por acción

Una lista suele necesitar menos que una página de detalle: el menú muestra el nombre
de un plato, la receta lo muestra todo. Da a cada acción su propio serializador:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostRow { pub id: i64, pub title: String }            // el menú

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostFull { pub id: i64, pub title: String, pub body: String } // la receta

ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .serializer::<PostFull>()       // toda acción sin el suyo
    .list_serializer::<PostRow>()   // solo la lista
    .tenant_router("/api/posts");
```

```text
GET /api/posts      { "count": 1, …, "results": [ { "id": 1, "title": "Hi" } ] }
GET /api/posts/1    { "id": 1, "title": "Hi", "body": "Long text" }
```

- `list_serializer`, `retrieve_serializer`, `create_serializer` y
  `update_serializer` sirven para una acción cada uno; `update` es PUT y PATCH.
  `serializer` cubre las acciones que no nombraste. Si el router sirve una acción sin
  ningún serializador mientras otra tiene uno, hay un panic al arrancar.
- **La respuesta a una escritura usa el serializador `retrieve`**: el cliente ve el
  mismo objeto tras guardar que tras un `GET`.
- `?ordering=` y los cursores usan el serializador de la lista: solo lo que la lista
  muestra puede ordenarla.
- Una lista carga solo las relaciones que muestra su propio serializador. Con un campo
  `method` conserva todos los joins de `select_related`, porque el método puede leer
  cualquiera de ellos.
- Si un serializador pone `requires_perm` en una columna, todos los que muestran o
  escriben esa columna lo necesitan también. Si no, hay un panic al arrancar: de nada
  sirve cerrar una puerta con llave si la otra está abierta.
- `#[derive(ViewSet)]` tiene un solo serializador; para uno por acción, usa el builder.

### Renderizar para quien llama

Las filas se renderizan con `from_model_in` / `to_value_in` y un
`SerializerContext`: el usuario autenticado y los codenames que tiene.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostOut {
    pub id: i64,
    #[serializer(source = "body", requires_perm = "posts.audit")]
    pub raw_body: String,                 // se omite sin el codename
    #[serializer(method = "is_mine", context)]
    pub mine: bool,
}

impl PostOut {
    fn is_mine(p: &Post, ctx: &SerializerContext) -> bool {
        ctx.user_id().is_some_and(|u| u.get() == p.author_id)
    }
}
```

Sin el codename, un create, update o partial update que envía un campo
`requires_perm` recibe un `403`. Los codenames se leen solo cuando un
serializador usa el contexto.

`requires_perm` y `context` necesitan la feature `tenancy`, como los codenames de arriba: sin ella el llamante es `None`, así que un campo `requires_perm` siempre está oculto y una escritura que lo envía siempre es `403`, incluso para un superusuario.

**Leer la petición.** Un método `context` también puede leer la petición:

```rust
fn title(p: &Post, ctx: &SerializerContext) -> String {
    match ctx.header("accept-language") {
        Some("fr") => p.title_fr.clone(),
        _ => p.title.clone(),
    }
}
```

| Método | Da |
|---|---|
| `ctx.header("accept-language")` | una cabecera; siempre `None` para `Authorization`, `Proxy-Authorization` y `Cookie`, que guardan secretos |
| `ctx.query("expand")` | un valor de `?expand=…`, decodificado (en `QUERY`, de su cuerpo) |
| `ctx.extension::<T>()` | un valor que tu middleware puso en la petición |

La query es texto escrito por un cliente: compruébalo antes de fiarte. Imprimir el
contexto con `{:?}` muestra solo el id del usuario y la marca de superusuario. En tu
propio handler o en una prueba unitaria, `SerializerContext::with_request(&parts)`
añade la petición.

### Entrada — las peticiones se validan y filtran

En `create` y `update`, cuando hay un serializador registrado:

1. **Se ejecuta la validación.** El `validate()` del serializador — cada
   `#[serializer(validate = "fn")]` por campo más el `validate` cruzado a nivel
   de contenedor — corre contra el cuerpo JSON. Ante un fallo, la petición se
   rechaza con `422 Unprocessable Entity` (`validation_failed`) con la forma de error
   indexada por campo en `details`: un objeto JSON indexado por nombre de campo con arreglos de mensajes, p. ej.
   `{"title":["title must be at least 3 characters"]}`.
2. **Filtrado de campos escribibles.** Solo se persisten los campos escribibles
   del serializador; los campos `read_only` y `method`/calculados que un cliente
   envía se **ignoran** (no se escriben), y los renombrados de `source` se
   resuelven a la columna del modelo. Así, un cliente no puede establecer un
   campo controlado por el servidor incluyéndolo en el cuerpo.

> **Por defecto los cuerpos son solo JSON.** Cualquier otro `Content-Type`, o
> ninguno, da `415 unsupported_media_type`, para que un formulario HTML de otro
> sitio no pueda escribir. `accept_forms()` lee también
> `application/x-www-form-urlencoded`; con autenticación por cookie o HTTP Basic,
> monta además una capa CSRF. Los cuerpos de formulario omiten `validate()` — no
> hay un valor tipado que validar — pero aún reciben el filtrado de campos escribibles.

Por debajo, esto son los métodos `validate()`, `writable_source_fields()` y
`from_writable_json()` del trait `ModelSerializer`, todos generados por
`#[derive(Serializer)]`. Consulta la [guía de serializadores](serializers.md) para
saber cómo escribir los validadores.

---

## Las dos formas de definir un ViewSet

Ambas producen un `axum::Router` con las mismas rutas CRUD.

**1. La macro derive** — declarativa, de un solo inquilino; conecta un
serializador con `serializer = …`:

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

**2. El builder** — `ViewSet::for_model(...)`, programático, tri-dialecto
(PostgreSQL / SQLite / MySQL) y consciente de la tenencia; conecta un serializador
con `.serializer::<S>()`:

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

Recurre al builder cuando necesites SQLite/MySQL, multi-tenencia, una
configuración construida en tiempo de ejecución, o los extras (throttling,
backends de filtro personalizados, paginación por cursor).

---

## Los endpoints CRUD

Montar en `/api/posts` conecta las seis operaciones REST:

| Verbo | Ruta | Acción | Éxito | Cuerpo |
|---|---|---|---|---|
| `GET` | `/api/posts` | **list** | 200 | sobre paginado (ver [Paginación](#paginación)) |
| `POST` | `/api/posts` | **create** | 201 | el objeto creado — *o un arreglo, para creación masiva* |
| `GET` | `/api/posts/{pk}` | **retrieve** | 200 | el objeto |
| `PUT` | `/api/posts/{pk}` | **update** (completa) | 200 | el objeto actualizado |
| `PATCH` | `/api/posts/{pk}` | **partial update** | 200 | el objeto actualizado (solo cambian los campos suministrados) |
| `DELETE` | `/api/posts/{pk}` | **destroy** | 204 | vacío |

Una barra final en el prefijo de montaje es opcional. Solo se conectan estos seis
verbos, más una acción de colección `QUERY` (RFC 10008) cuando la característica
`admin` está activa. Las rutas se construyen con `axum::routing::get`, así que
axum responde al `HEAD` desde el handler `GET`; `OPTIONS` no está cableado. La **creación masiva** viene gratis:
haz `POST` de un *arreglo* JSON y cada elemento se inserta en orden, **dentro de una
transacción**. Un elemento inválido rechaza todo el lote y **no deja nada atrás** — lo
detecte la validación o la base de datos.

> Esa segunda mitad no era cierta en versiones antiguas.
> La validación era atómica; las escrituras eran un `INSERT` cada una sin transacción,
> así que una violación de unicidad o de clave foránea en el elemento 5 confirmaba los
> elementos 0–4, devolvía `400 bulk entry 5` y no nombraba ninguna de las filas creadas.
> Esas violaciones son justo la clase que la validación no puede decidir de antemano.

Un lote admite como mucho 1000 filas (`max_bulk_create(n)`; más es un `413`), y
cada fila gasta una unidad del throttle de `create`.

En un modelo `#[rustango(soft_delete)]`, `DELETE` marca la columna en lugar de
borrar, y todas las acciones tratan una fila con borrado lógico como inexistente.

---

## Elegir qué operaciones exponer

Para un recurso de **solo lectura** (solo list + retrieve), añade `read_only`:

```rust
#[viewset(model = Post, fields = "id, title", read_only)]    // macro
ViewSet::for_model(Post::SCHEMA, &["id", "title"]).read_only() // builder
```

Para dejar fuera acciones de escritura sueltas, llama a `.without(..)` en el
builder. El verbo descartado no se monta (responde `405`) y falta en el
documento OpenAPI. `Update` cubre PUT y PATCH.

```rust
use rustango::api::viewset::WriteAction;

// todo excepto DELETE
ViewSet::for_model(Post::SCHEMA, &["id", "title"]).without(WriteAction::Destroy)
```

---

## Referencia del atributo `#[viewset(...)]`

| Clave | Ejemplo | Por defecto | Qué hace |
|---|---|---|---|
| `model` | `model = Post` | **requerido** | El modelo sobre el que se construye el recurso. |
| `serializer` | `serializer = path::To::S` | ninguno | Conecta un serializador para **salida + entrada** tipadas (ver [arriba](#el-matrimonio-con-el-serializador-entrada--salida)). |
| `fields` | `"id, title, body"` | **obligatorio** | Los únicos campos que las respuestas muestran y los bodies pueden escribir; las demás claves se ignoran. Un serializador la restringe. |
| `filter_fields` | `"author_id, status"` | ninguno | Campos filtrables vía `?field=value` (+ lookups). |
| `search_fields` | `"title, body"` | ninguno | Campos con los que coincide la caja `?search=` (OR sin distinción de mayúsculas). |
| `ordering` | `"-published_at, id"` | ninguno | Orden por defecto (`-` = DESC). |
| `page_size` | `20` | 20 | Filas por página (el `?page_size=` del cliente se limita a 100). |
| `read_only` | *(flag)* | apagado | Expone solo GET (list + retrieve). |
| `allow_anonymous` | *(flag)* | apagado | Indica que las acciones de escritura sin codenames deben ser abiertas; sin él (ni `read_only`) no se montan. |
| `accept_forms` | *(flag)* | apagado | Lee también cuerpos urlencoded; sin él solo se lee JSON y lo demás da `415`. |
| `permissions(...)` | `permissions(create = "posts.add")` | ninguno | Codenames de permiso por acción; requiere `tenancy`. |

---

## Referencia del builder

`ViewSet::for_model(SCHEMA, &["id", "title"])` recibe la lista de campos: los únicos
que las respuestas muestran y los bodies pueden escribir. Cada otro método devuelve `Self`:

| Método | Propósito |
|---|---|
| `serializer::<S>()` | Conecta un serializador para salida + entrada tipadas (tri-dialecto). |
| `list_serializer::<S>()` / `retrieve_serializer` / `create_serializer` / `update_serializer` | Otro serializador para esa acción ([ejemplo](#un-serializador-por-acción)). |
| `select_related(&["author"])` | Une las filas FK para campos `nested` / `slug`. |
| `prefetch_related(&["tags"])` / `prefetch_related_filtered("tags", qs)` | Carga los campos `many`, una consulta por relación. |
| `filter_fields(&["…"])` | Habilita el filtrado `?field=value`. |
| `search_fields(&["…"])` | Habilita `?search=`. |
| `ordering(&[("field", desc)])` | Orden de clasificación por defecto. |
| `ordering_fields(&["…"])` | Lista blanca de qué campos puede usar `?ordering=`. |
| `page_size(n)` | Tamaño de página por defecto (≤ 100). |
| `max_page_size(n)` | Sube o baja el propio tope del cliente (100 por defecto). |
| `envelope(Envelope::new("data").field("status", "success"))` | Pone cada cuerpo de éxito dentro de un objeto exterior ([ejemplo](#mantener-la-forma-json-que-tus-clientes-conocen)). |
| `page_size_param("per_page")` | Renombra la clave de consulta `?page_size=`. |
| `unpaged(max_rows)` | Envía todas las filas de una vez, como mucho `max_rows`; más es un `400` ([ejemplo](#una-lista-corta-sin-páginas)). |
| `max_offset(n)` | Fila más profunda para `?offset=` / `?page=`; por encima un 400 (10 000 por defecto, `0` lo quita). |
| `count(false)` | Omite el `COUNT(*)`; `count` es entonces `null`. |
| `pk_param(name)` | Renombra el parámetro de ruta de las rutas de detalle (`pk_param_name()` lo lee). |
| `openapi_query(bool)` | Describe la ruta `QUERY` en el documento OpenAPI generado (necesita herramientas de OpenAPI 3.2). Apagado por defecto; la ruta se monta igualmente. |
| `related_filter(fk_field, backend)` | Limita qué filas destino puede nombrar una FK del cuerpo; cualquier otra es un `422`. |
| `write_hooks(MyHooks)` / `hook_timeout(limit)` | Ejecuta tu código alrededor de cada escritura, en su transacción ([ejemplo](#ejecutar-tu-código-al-guardar-una-fila-write_hooks)). |
| `lookup_field("slug")` | Nombra las filas en la URL por este campo único ([ejemplo](#lookup_field-una-url-bonita-en-lugar-de-un-número)). |
| `upsert_on_put()` | Un `PUT` sobre una clave ausente crea la fila ([ejemplo](#upsert_on_put-put-crea-una-fila-que-no-existe)). |
| `singleton()` | Una fila por llamante en el prefijo, elegida por los filter backends ([ejemplo](#singleton-una-fila-por-usuario-en-una-url-fija)). |
| `read_only()` | Solo GET. |
| `allow_anonymous()` | Las escrituras sin codenames son intencionadas; sin él no se montan. |
| `accept_forms()` | Lee también cuerpos urlencoded (por defecto: solo JSON, si no `415`). |
| `strict_bodies(true)` | Un cuerpo de escritura (JSON o formulario) con una clave de primer nivel desconocida o de solo lectura da `400` y nombra cada clave (por defecto: se ignoran). Las claves dentro de un campo JSON no se revisan. |
| `max_bulk_create(n)` | Máximo de filas que puede llevar una creación masiva (1000 por defecto). |
| `permissions(ViewSetPerms::default().with_list(…))` / `permissions_for_model::<T>()` | Compuertas de codename por acción; ambas requieren `tenancy`. |
| `cursor_pagination("id")` / `cursor_pagination_desc("id")` | Paginación por keyset (omite `COUNT(*)`). Cualquier columna NOT NULL de orden total: entero, timestamp, fecha, uuid o cadena. |
| `limit_offset_pagination()` | Ventaneo `?limit=&offset=`. |
| `pagination(PaginationStyle::…)` | Establece el estilo explícitamente. |
| `filter_backend(closure)` | Añade predicados `WHERE` personalizados más allá de `filter_fields`. |
| `throttle(…)` / `throttle_all(max, secs)` | Límites de tasa de ventana fija por acción; `QUERY` gasta el presupuesto de list. |
| `skip_object_permissions()` | Omite los hooks de permiso por objeto y los scopes de queryset de la app, para una API que protege sus filas por su cuenta. Los hooks del framework siguen ejecutándose. |
| `view_hook_scan_cap(n)` | Máximo de filas que una lista lee para el hook `"view"` (2 000 por defecto, 10 000 en el admin; como mucho 100 000); por encima, una lista por página u offset es un `400` (el modo cursor sigue funcionando). Un campo de serializer `nested` / `many` / `slug` hacia una tabla con hook `view` hace fallar el montaje, salvo con `skip_object_permissions()`; los scopes de queryset se aplican a las filas relacionadas. |
| `router(prefix, pool)` | Monta tri-dialecto (PG / SQLite / MySQL). |
| `tenant_router(prefix)` | *(tenencia)* monta con resolución de inquilino por petición. |

Con `strict_bodies(true)`, un `POST {"title": "Hi", "titel": "x", "id": 9}`
(`id` es de solo lectura) responde:

```text
400 {"error":"bad_request","message":"invalid input","status":400,
     "details":{"titel":["unknown or read-only field"],"id":["unknown or read-only field"]}}
```

Cada clave culpable recibe el mismo mensaje, así que un rechazo no dice qué
columnas existen. Una clave que bloquea un codename sigue respondiendo `403`.
Funciona igual en cada backend y en ambos modos de tenant.

---

## Filtrado, búsqueda y ordenación

Todo gobernado por parámetros de consulta en el endpoint de **listado**.

**Filtrado** — cada entrada de `filter_fields` acepta `?field=value` (exacto) más
lookups vía un sufijo `__`:

```
?status=published
?author_id__in=1,2,3
?published_at__gte=2026-01-01
?title__icontains=rust
?body__isnull=false
```

Lookups soportados: `iexact`, `ne`, `gt`, `gte`, `lt`, `lte`, `in`, `not_in`,
`range` (`lo,hi`), `contains`, `icontains`, `startswith`, `istartswith`,
`endswith`, `iendswith`, `isnull`, y las partes de fecha `year`, `month`, `day`,
`hour`, `minute`, `second`, `quarter`, `week`, `week_day`, `date`, seguidas
opcionalmente de una comparación (`created_at__date__gte=2026-01-01`). Sin
sufijo = exacto. Una fecha simple en un `__gte` / `__lte` sobre un datetime cubre
todo ese día UTC.

Un valor vacío no filtra. Un lookup desconocido o un valor que no se puede
interpretar es un `400` que nombra el parámetro; con un `filter_backend`
registrado, un lookup desconocido se deja al backend. Los lookups LIKE necesitan
un campo de texto. Los campos que no están en `filter_fields` se ignoran.

**Rutas de claves JSON** — `filter_fields(&["data"])` no abre ninguna clave dentro de `data`.
Lista cada ruta con el tipo JSON al que se interpreta su valor:

```rust
.filter_json_paths(&[("data__status", JsonAs::String), ("data__count", JsonAs::Number)])
```

`?data__status=open`, `?data__count__gt=5` y `?data__count__in=1,2` filtran
entonces como los [lookups por ruta de claves](orm.md#lookups-por-ruta-de-claves)
del ORM. Solo coincide la ruta listada más un lookup; una clave más profunda no
es un filtro. Un valor que no se interpreta al tipo declarado es un `400`.

**Búsqueda** — `?search=term` coincide con `search_fields` mediante un OR sin
distinción de mayúsculas.

**Ordenación** — `?ordering=field,-other` (`-` = DESC). Cualquier campo que la
respuesta muestra (con un serializador, los campos que renderiza) es ordenable a menos que establezcas `.ordering_fields([...])` para restringirlo. Sin
un parámetro, se aplica el `ordering` por defecto, o si no el `default_order` del
modelo; la clave primaria siempre desempata. Todos se componen.

---

## Paginación

> **Trampa — pagina sobre un orden determinista.** La paginación por número de
> página y por limit/offset asume una clasificación estable; ordenar por una
> columna no única (o por ninguna) permite que las filas se desplacen entre
> páginas — duplicadas u omitidas. Añade siempre un desempate único, p. ej.
> `ordering = "-published_at, id"`. (Ambas también ejecutan `COUNT(*)` por
> llamada; la paginación por cursor lo omite para tablas grandes.)

Tres estilos; el de número de página es el predeterminado. El sobre de listado
difiere según el estilo:

**Número de página** (por defecto) — `?page=2&page_size=20`:

```json
{ "count": 137, "page": 2, "page_size": 20, "last_page": 7, "results": [ … ] }
```

**Cursor** — `.cursor_pagination("id")` (o `_desc`); omite `COUNT(*)`, ideal para
tablas muy grandes. El campo debe tener un **orden total**: un entero, timestamp,
fecha, uuid o cadena. `"id"` es la elección habitual; un timestamp `created_at`
es la otra, y es lo que quieres en una tabla de solo inserción. Una columna
float, bool, json o blob provoca un panic al construir en lugar de fallar en cada
petición. `?cursor=<token>&page_size=20`:

```json
{ "page_size": 20, "next": "<opaque-cursor-or-null>", "results": [ … ] }
```

**Limit/offset** — `.limit_offset_pagination()`. `?limit=20&offset=40`:

```json
{ "count": 137, "limit": 20, "offset": 40, "results": [ … ] }
```

`page_size` / `limit` se limitan a `max_page_size` (100 por defecto).

### Mantener la forma JSON que tus clientes conocen

Los clientes de una API anterior quizá esperan cada respuesta dentro del mismo
objeto exterior, un **envelope** (sobre): la carta son tus datos, el sobre es lo
que los envuelve en el viaje. Quizá también llaman de otra forma al tamaño de
página. Ambas cosas son una línea:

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

- El sobre rodea cada éxito: lista, detalle, creación (una o varias),
  actualización y `QUERY`. Un error nunca va dentro (los errores se cambian con
  [`ErrorFormat`](api-conventions.md)), y un borrado sigue respondiendo un `204`
  vacío.
- `field(name, value)` añade un valor fijo, para que el documento
  [OpenAPI](openapi.md) pueda describir el mismo objeto.
- `page_size_param` solo renombra la clave de consulta. El antiguo `?page_size=`
  ya no hace nada, y la clave `page_size` de la respuesta conserva su nombre.
  `max_page_size` sigue siendo el tope. `"limit"` también sirve.
- Un nombre que ya significa otra cosa (`page`, `cursor`, `offset`, `ordering`,
  `search` o uno de tus filtros) provoca un panic al arrancar.

¿Construyes a mano los enlaces siguiente y anterior? Dales el mismo nombre:

```rust
use rustango::api::pagination::page_number_links;

let links = page_number_links("/api/posts", 2, 10, 137).page_size_param("per_page");
// links.next == Some("/api/posts?page=3&per_page=10")
```

### Una lista corta sin páginas

Algunas tablas son cortas y lo seguirán siendo: países, monedas, ajustes. El cliente
las quiere de una vez. `unpaged(max_rows)` envía todas las filas:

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

- `max_rows` es un límite de seguridad, de 1 a 10 000. Si coinciden más filas, la
  respuesta es un `400` que lo dice. Nunca recibes una lista incompleta sin aviso.
- Los filtros, `?search=` y `?ordering=` funcionan; `?page=` y `?page_size=` no hacen nada.
- `count` es el número de filas enviadas, así que no hay una consulta `COUNT(*)` extra.
- Con paginación por cursor o limit/offset hay un panic al arrancar: elige una.

### Paginar a mano

Un endpoint escrito a mano o una lista HTML pueden usar los mismos helpers que el ViewSet. `Paginator` solo conoce números, nunca filas: le das el número de filas y el tamaño de página, y ejecutas la consulta tú con el `limit` y el `offset` que calcula. Un número de página demasiado pequeño o grande se acota, así que un `?page=` malo nunca da error.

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

Para un paginador HTML, `paginator.get_elided_page_range(page.number, 3, 2)` da las marcas de `1 2 … 11 12 13 … 49 50`. Para una tabla muy grande, `CursorPaginator` pagina por una clave en vez de por un offset; el `WHERE` lo escribes tú.

---

## Validación

Con un **serializador conectado**, la ruta de create/update ejecuta los
validadores del serializador y devuelve `422`s indexados por campo — la forma
recomendada de validar (ver [el matrimonio](#el-matrimonio-con-el-serializador-entrada--salida)
y la [guía de serializadores](serializers.md#validación)). Se ejecutan tres capas:

- **Restricciones declarativas** — `max_length` / `min_length` / `min` / `max`, y
  por defecto el campo **hereda del modelo** `max_length` / `min` / `max` /
  `choices`. Así, una columna `#[rustango(max_length = 200)]` se verifica en
  longitud en la API sin configuración extra, convirtiendo los `500`s que serían por restricción de BD en `422`s
  amigables con `details` como `{"title":["Ensure this value has at most 200 characters."]}`.
- **Por campo** `validate = "fn"` y un hook `validate` **cruzado** — tus reglas
  personalizadas (formatos, entre campos, lógica de negocio).

Independientemente de un serializador, la ruta de escritura siempre aplica el
**esquema**:

- **Los tipos se coaccionan y verifican** — un valor `i64` / `DateTime` / `Uuid` /
  `bool` inválido es un `400` que nombra el campo.
- **Los tipos JSON deben encajar con el campo** — un número, bool, array u objeto JSON
  nunca se lee como texto: `true` o `5` en un campo de cadena, o `1` en un bool, es un
  `400`. Los arrays y objetos solo encajan en campos JSON, array, rango, hstore, vector
  y geometría. Las cadenas JSON se leen como antes (`"5"` rellena un campo entero).
- **Requerido / NOT NULL** — un campo no anulable faltante (o cadena vacía para un
  `String` no anulable) es un `400`; los campos anulables aceptan vacío → `NULL`.
  En un cuerpo JSON solo `null` es `NULL`: `""` en un `String` anulable sigue siendo `""`.
- **Números** — NaN e infinito dan un `400`; un decimal enviado como número JSON
  conserva todos sus dígitos.
- **Restricciones de base de datos** — una clave duplicada es un `409`
  (`conflict`); las claves foráneas y las restricciones check afloran como un
  `400` en INSERT/UPDATE.

Así que incluso sin un serializador obtienes validación de tipo + requerido +
restricción de BD; conecta un serializador para obtener verificaciones
declarativas de longitud/rango/choice (heredadas automáticamente) más tus propias
reglas por campo y entre campos.

### Formas de respuesta de error

Todo error de un ViewSet es un cuerpo [`ApiError`](api-conventions.md), la misma
forma que envían tus propios handlers:

```json
{"error": "<machine code>", "message": "<sentence>", "status": 400}
```

- `error` es un código estable (`bad_request`, `unauthorized`, `not_found`,
  `validation_failed`, `rate_limited`, `internal_error`, …). Ramifica según él.
- La validación del serializador es un `422` `validation_failed`, con el mapa por
  campo en `details`:
  `{"title": ["Ensure this value has at most 200 characters."], "non_field_errors": [ … ]}`.
  Los `400` de coerción de tipos y de campo requerido de arriba son
  `bad_request`, con el motivo en `message`; un `400` de restricción de base de
  datos oculta el texto del driver.
- Un `5xx` nunca lleva la causa salvo que `RUSTANGO_DISCLOSE_ERRORS` esté
  definida. Se registra en el log; `message` es genérico.

**Otra forma para los errores.** Los clientes antiguos pueden esperar su propio
cuerpo de error. Da al router un formato de error, una función pequeña que escribe el
cuerpo:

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

Escribe cada rechazo: un cuerpo inválido, un permiso que falta, un `404`. El estado y
las cabeceras como `Retry-After` se mantienen. Consulta los
[formatos de error](api-conventions.md).

---

## Permisos y throttling

> **Las lecturas son públicas por defecto; las escrituras no.** Un ViewSet sin
> codenames sirve list y retrieve a cualquiera y no se monta mientras create,
> update o destroy no tengan ninguno, salvo con `read_only` o `allow_anonymous`.

**Los permisos** protegen cada acción con codenames (OR dentro de una acción):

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

Cada acción acepta también una lista «uno de», `with_list_any(…)` … `with_destroy_any(…)`:
el usuario necesita además uno de esos codenames, por ejemplo `posts.view` o
`posts.change`. Una petición lee los codenames del usuario una sola vez, haga las
comprobaciones que haga.

Las mismas reglas protegen una ruta normal: `.require_perm("posts.view")`,
`.require_any_perm(&["posts.view", "posts.change"])` o
`.require_all_perm(&[…])`, dentro de `require_auth`. Un handler o una acción
propia lee los codenames del llamante con el extractor `CallerPerms`, que
reutiliza la lectura de la petición:

```rust
use rustango::auth::permissions::CallerPerms;

async fn export(perms: CallerPerms) -> StatusCode {
    if !perms.has_any(&["posts.view", "posts.export"]) {
        return StatusCode::FORBIDDEN;
    }
    StatusCode::OK
}
```

`require_perm` acepta las mismas reglas que los decoradores: un codename, un
`String`, un array (todos ellos) o una `PermRule`. `CallerPerms` lee el usuario
de la capa de auth o, si no hay, el de la sesión del tenant, así que también
funciona tras las puertas de los decoradores.

En `tenant_router` el usuario debe pertenecer al tenant enrutado. En un
`.router(prefix, pool)` con pool fijo solo cuenta un usuario que tu propia capa
de auth de base única puso en la petición; el usuario de un tenant (`require_auth`,
una sesión) recibe `403`. Con tenancy, monta los ViewSets protegidos con `tenant_router`.

Una lista de acción vacía = sin verificación. La aplicación lee un usuario
autenticado de la petición (la integración de autenticación de `tenancy`); los
superusuarios la eluden, un usuario ausente se deniega. `.permissions_for_model::<Post>()`
autocompleta los codenames estándar `<table>.view` / `.add` / `.change` /
`.delete` (`posts.view`, … para la tabla `posts`). Los codenames requieren la
feature `tenancy`: sin ella, un ViewSet que los fije se niega a montarse, con un
panic que indica la solución. En una app de una sola base, pon tu propia capa de
auth delante y usa `allow_anonymous`, o `read_only`. [Primeros pasos, Paso 14](getting-started.md#paso-14-registro-inicio-de-sesión-y-autenticación-jwt)
muestra esa capa completa: lectura pública, escrituras con token Bearer.

**Permisos por objeto.** Un ViewSet ejecuta los mismos hooks que el admin
(`register_object_permission!`, `register_queryset_scope!`): `add` al crear (un
bulk create es todo o nada, `403` con `{"details": {"index": i}}`); `view` al
leer, actualizar y eliminar (oculto es `404`), luego `change` o `delete` (`403`,
también con soft delete); `view` en listas (las filas ocultas salen de la página
y del `count`; por encima de `view_hook_scan_cap`, una lista por página u offset
es un `400`: añade un scope de queryset o usa paginación por cursor). Los scopes de queryset acotan cada lectura y escritura; una escritura cuya fila saldría de ellos es un `403`, igual que una creación o actualización que el hook `view` ocultaría. Los hooks leen la fila bloqueada en la transacción de escritura; una credencial de otro tenant es un `403`. `change` solo
comprueba la fila guardada. `auth::object_permissions::Actor::of(&parts)` le dice a un
hook quién pregunta: un usuario de tenant (`TenantUser`: una sesión del admin de
tenant o un token de usuario), una sesión del admin simple (`AdminUser`, su id una
fila de `rustango_admin_users`), un operador, un agente o nadie. Un hook que hace
`match` sobre `Actor` necesita un brazo `AdminUser`. Un token de agente nunca es superuser. `ViewSet::for_model`
y las cinco vistas de plantilla rechazan `rustango_api_keys`, `rustango_agents`, `rustango_agent_grants`,
`rustango_operators`, `rustango_admin_users`, las tablas de permisos
(`rustango_permissions`, `rustango_roles`, `rustango_role_permissions`, `rustango_user_roles`, `rustango_user_permissions`)
y las tablas SSO.

**El throttling** aplica límites de ventana fija por cliente, por acción:

```rust
ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .throttle_all(60, 60)              // 60 requests / 60s per client, every action
    .router("/api/posts", pool);
```

Sobre el límite → `429 Too Many Requests` + `Retry-After`. Los contadores son por
proceso; la clave del cliente es la IP de cliente de confianza (`TrustedRealIp`,
si no el socket; ver [security.md](security.md)).
Con `tenant_router` cada inquilino tiene sus propios presupuestos.

---

## Ejecutar tu código al guardar una fila: `write_hooks`

Un **hook** es una función tuya que el framework llama en un momento fijo. Piensa en un
paquete: puedes mirar dentro antes de cerrar la caja y pegar una etiqueta después. Escribe
los momentos que necesites; los demás no hacen nada.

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

| Método | Cuándo |
|---|---|
| `before_save` | el cuerpo pasó todas las comprobaciones, aún no se ha escrito nada |
| `after_save` | la fila está escrita, pero aún sin confirmar (commit) |
| `before_delete` / `after_delete` | alrededor de un borrado, suave o no |

Todo ocurre en una sola **transacción**: se guarda todo o no se guarda nada. Si un hook
devuelve un error, la fila vuelve a ser como era.

| En `ctx` | Da |
|---|---|
| `old()` | la fila guardada antes de esta escritura, bloqueada; `None` al crear |
| `get(Post::title)?` | el valor que guarda esta escritura; `None` si no toca la columna |
| `set(Post::slug, "hi")?` | guarda otro valor, también en una columna que la API oculta; solo en `before_save` |
| `tx()` | la transacción, para tus propias consultas |
| `key()` | la clave primaria; `None` al crear hasta que la fila está escrita |
| `parts()`, `user_id()`, `is_superuser()` | la petición y el usuario que inició sesión |
| `after_commit(work)` | trabajo para cuando la fila esté guardada de verdad, como un correo |

Conviene saber:

- **Lo que pones se comprueba otra vez**: las reglas del campo y si quien llama puede
  enlazar esa clave foránea. Antes del commit la fila debe seguir al alcance de quien
  llama; si no, la respuesta es un `403`.
- `set` rechaza una columna que fija un filter backend, una que guarda un secreto, una que
  solo puede cambiar un superusuario, la del borrado suave, una columna generada y la clave
  de una fila guardada. Es un fallo del hook, así que es un `500` registrado.
- Un `ApiError` se envía tal cual. Una consulta fallida es un `500`. Si la base de datos
  detiene dos escrituras que se esperan entre sí (un **deadlock**), toda la escritura se
  repite una vez, hooks incluidos; otro conflicto perdido es un `503`.
- Un hook también se ejecuta cuando un `PATCH` no cambia nada. Una creación masiva ejecuta
  todos los `before_save`, escribe las filas y ejecuta todos los `after_save`.
- El trabajo de `after_commit` se descarta si la escritura falla. La respuesta lo espera, y
  un error en él solo se registra. Dentro de un bloque `atomic` abierto, espera a ese bloque.
- **Usa `ctx.tx()`, no un pool**, y no hagas llamadas de red lentas en un hook: otras
  peticiones esperan la fila que tienes. Todos los hooks de una escritura tienen 10 segundos
  en total; después la respuesta es un `503`. Cámbialo con
  `.hook_timeout(Duration::from_secs(3))`.
- Las señales de modelo (`post_save` y las demás) no se disparan en las escrituras de un
  ViewSet; usa un hook.
- Con hooks de otro modelo hay un panic al arrancar.
- `#[derive(ViewSet)]` no tiene hooks; usa el builder.

---

## Buscar una fila por otro campo, crear con PUT, una fila por usuario

### `lookup_field`: una URL bonita en lugar de un número

Por defecto, la URL nombra una fila por su clave primaria: `/api/pages/42`. Un **campo
de búsqueda** (lookup field) es otra columna que nombra la fila, por ejemplo un slug (un
nombre corto, cómodo en una URL):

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

- El campo debe ser único, no nulo, un entero, un texto o un UUID, y estar en los campos
  que muestran las respuestas. Si no, el router entra en pánico al arrancar y dice por qué.
- La comparación es exacta en todas las bases: `Hello` no encuentra `hello`. (MySQL suele
  ignorar mayúsculas; aquí no.) En MySQL, dos slugs que solo difieren en mayúsculas chocan
  igualmente al guardar: un `409`.
- Tras la búsqueda, la petición sigue con la clave primaria, así que las demás reglas
  funcionan como antes.

### `upsert_on_put`: PUT crea una fila que no existe

Un **upsert** es «actualizar, o insertar si falta». Con `upsert_on_put()`, un `PUT` sobre
una clave sin fila la crea, en esa clave:

```rust
ViewSet::for_model(Page::SCHEMA, &["id", "slug", "title"])
    .lookup_field("slug")
    .upsert_on_put()
    .tenant_router("/api/pages");
```

```text
PUT /api/pages/about {"title": "About us"}     201  Location: /api/pages/about
PUT /api/pages/about {"title": "About"}        200  (la fila ya existe: reemplazada)
```

- Para crear, quien llama necesita el codename de **creación**; para reemplazar, el de
  **actualización**. Con solo uno, el otro caso responde `404` o `403`.
- La creación sigue las reglas de la creación: sus campos escribibles, los valores fijados
  por los filter backends, sus hooks `add` y su límite de peticiones.
- Si el cuerpo nombra otra clave que la URL, la respuesta es un `400`. Un cuerpo JSON puede
  omitir la clave: viene de la URL.
- La clave la elige el cliente: un campo de búsqueda, o una clave primaria que la base no
  numera. Con una clave autonumérica, el router entra en pánico al arrancar.
- Dos `PUT` para la misma clave nueva a la vez: uno crea la fila y el otro la reemplaza.
  Dentro de tu propio bloque `atomic` abierto, el segundo puede recibir `409` o `503`.
- Quien puede crear puede saber que una clave está ocupada, incluso por una fila que no
  ve: recibe un `404` en lugar de una fila nueva. Cualquier campo único revela lo mismo.

### `singleton`: una fila por usuario, en una URL fija

Algunos datos tienen una fila por usuario, como los ajustes. Una ruta **singleton** sirve
esa fila en el propio prefijo, sin clave en la URL. Tu filter backend elige la fila:

```rust
ViewSet::for_model(Settings::SCHEMA, &["theme", "language"])
    .filter_backend(OwnedBy::new("user_id"))
    .singleton()
    .upsert_on_put()
    .tenant_router("/api/me/settings");
```

```text
GET   /api/me/settings                      404   (nada guardado aún)
PUT   /api/me/settings {"theme": "dark"}    201
PATCH /api/me/settings {"language": "fr"}  200
GET   /api/me/settings                      200 {"theme": "dark", "language": "fr"}
```

- Solo monta `GET`, `PUT` y `PATCH`: ni lista, ni `POST`, ni `DELETE`.
- Necesita al menos un filter backend; si no, el router entra en pánico al arrancar.
- Con `upsert_on_put()`, un `PUT` crea la fila. Un filter backend debe fijar entonces un
  campo **único** (aquí `user_id`), para que dos primeras peticiones no creen dos filas.
  Sin eso, la creación es un `500` registrado en el log.
- Si el filtro aún encuentra dos filas, la respuesta es un `500` registrado: corrige el backend.

`#[derive(ViewSet)]` no tiene ninguno de los tres; usa el builder. Funcionan igual en
PostgreSQL, MySQL y SQLite, con `router` y `tenant_router`.

---

## Acciones personalizadas más allá de CRUD

No hay ningún atributo para añadir rutas extra a un ViewSet — es estrictamente las seis rutas
CRUD. Para endpoints adicionales, monta tus propios handlers junto al ViewSet:

```rust
use axum::{Router, routing::{get, post}};

let api = Router::new()
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).router("/api/posts", pool.clone()))
    .route("/api/posts/stats", get(post_stats))
    .route("/api/posts/bulk_archive", post(bulk_archive));
```

Para lógica `WHERE` adicional, `.filter_backend(…)` aporta predicados sin una ruta
separada.

### Acotar filas al principal autenticado

Un backend se ejecuta en **cada** acción — `list`, `retrieve`, `update`,
`destroy` — de modo que acota el queryset base de todas las rutas. Una fila que
el backend excluye es un **404** en las rutas de ítem, no un 403: un 403
confirmaría que el id existe.

La identidad debe provenir de la credencial, nunca de la cadena de consulta. Un
filtro `?owner_id=` no es un ámbito — es un parámetro que el llamador elige.

Un ámbito solo restringe la lectura. Un backend dueño de una columna implementa también
`write_pins`: la creación guarda el propietario, la actualización no puede cambiarlo, y
`WritePin::Deny` rechaza la escritura con un 403.

Los ámbitos globales estáticos de un modelo también limitan lo que se lee, no lo que se
escribe: una creación o actualización puede salir del ámbito (201 solo con la clave, o 204).
Para una frontera de seguridad, usa un backend de filtro con `write_pins`.

Una escritura devuelve su fila completa solo a quien tiene el permiso `retrieve`;
los demás reciben solo `{"<pk>": …}` (uno por fila en una creación masiva). Una
creación individual también envía una cabecera `Location` que apunta a la ruta
de detalle.

Una FK que fija un body debe nombrar una fila que muestren los ámbitos globales
del destino; una actualización puede reenviar el valor que la fila ya tiene. Para
restringirla más, añade un backend para ese campo; se ejecuta contra el modelo de
destino, y cualquier otra fila es un 422:

```rust
ViewSet::for_model(Comment::SCHEMA, &["id", "body", "post_id"])
    .related_filter("post_id", OwnedBy::column("author_id"))
```

#### `OwnedBy` — el backend incluido

La mayoría de los recursos con dueño necesitan exactamente una regla: *filas cuya
columna de propiedad es el llamador*. Nombra la columna y móntala.

```rust
use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};
use rustango::api::viewset::{OwnedBy, ViewSet};

let auth = JwtAuth::new(Config::default()); // uno solo, que también sirve `auth.router()`
ViewSet::for_model(Note::SCHEMA, &["id", "body"])
    .filter_backend(OwnedBy::column("member_id"))
    .tenant_router("/api/notes")
    .layer(axum::middleware::from_fn_with_state(auth.clone(), require_bearer))
```

Cualquier columna funciona — `owner_id`, `member_id`, `author_id` — porque el
backend toma el nombre en lugar de asumir una convención. Falla cerrado en las dos
formas en que puede estar mal: una petición no autenticada y una columna que el
modelo no tiene coinciden ambas con **nada**, de modo que un error tipográfico al
montar no puede convertirse en "sin predicados, devuelve la tabla".

`OwnedBy` fija su columna al escribir: la creación guarda al llamador diga lo que diga el
cuerpo, la actualización nunca mueve la fila, y una escritura sin principal es un 403.

Los superusuarios no son especiales por defecto; `.superuser_sees_all()` lo
habilita, porque "los admins ven todo" es una decisión de producto, no del
framework.

#### Restringir a un sujeto que actúa

Algunas apps inician sesión con una cuenta que actúa por otra fila: personal
trabajando el registro de un cliente, un usuario de portal ligado a una persona.
`OwnedBy::subject(kind, column)` restringe a ese sujeto en lugar del usuario, en las
mismas acciones y con el mismo pin de escritura.

```rust
use rustango::auth::{ActingSubject, Principal, SubjectResolver};
use rustango::tenancy::middleware::RouterAuthExt as _;

struct PortalCustomer;

impl SubjectResolver for PortalCustomer {
    async fn resolve(&self, p: &Principal, parts: &mut Parts) -> Option<ActingSubject> {
        let id = customer_of(p.user_id(), parts).await?; // tu búsqueda verificada
        Some(ActingSubject::new("customer", id))
    }
}

ViewSet::for_model(Invoice::SCHEMA, &["id", "customer_id", "total"])
    .filter_backend(OwnedBy::subject("customer", "customer_id"))
    .tenant_router("/api/invoices")
    .resolve_subject(PortalCustomer) // dentro de la capa de auth
    .layer(axum::middleware::from_fn_with_state(auth.clone(), require_bearer))
```

El sujeto viene solo de tu `SubjectResolver`, montado con
`resolve_subject` dentro de la capa de auth. Se ejecuta una vez por petición
autenticada; nunca se lee una cabecera, un campo del cuerpo ni un `ActingSubject`
insertado por otro código. Sin sujeto, o con uno de otro tipo, falla cerrado como
sin principal: una lista vacía, un 404 en los elementos y un 403 al escribir. Para
un hook `register_queryset_scope!`,
`ActingSubject::scope(parts, "customer", "customer_id")` da el mismo filtro.

#### De dónde viene la identidad

[`Principal`] es el único tipo de identidad, resuelto a partir de lo que sea que
verificó la petición — un `Principal` explícito, un `AuthenticatedUser` dejado por
un middleware de sesión o Bearer, o un token de agente MCP (que actúa como el
usuario que lo acuñó). No autentica nada por sí mismo; solo lee lo que un
middleware verificador ya demostró, de modo que nada puede insertar uno sin
verificar primero una credencial.

`require_bearer` es ese middleware para una API JSON: verifica el token de acceso
contra el inquilino resuelto, vuelve a leer la fila del usuario (una cuenta
desactivada deja de funcionar en la siguiente petición, no cuando el token
expira), e inserta tanto `AuthenticatedUser` como `Principal`. Úsalo como
extractor en cualquier lugar:

```rust
use rustango::auth::{OptionalPrincipal, Principal};

async fn mine(principal: Principal) -> String {          // 401 when absent
    format!("user {}", principal.user_id())
}

async fn home(OptionalPrincipal(who): OptionalPrincipal) -> String {
    who.map_or("anonymous".into(), |p| format!("user {}", p.user_id()))
}
```

#### Escribir tu propio backend

Cuando la propiedad no es una sola columna — un equipo compartido, una fila con
borrado lógico, una ventana de fechas — implementa el trait y sobrescribe
`filter_with`, que recibe los `Parts` de la petición:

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

`filter_with` recae por defecto en `filter`, de modo que un backend que no
necesita la petición — incluida la forma de closure simple — implementa solo
`filter` como antes.

`match_nothing` es la rama de fallo cerrado, y conviene usarla en lugar de
escribirla a mano: devuelve `col IS NULL AND col IS NOT NULL`, una contradicción
que no vincula parámetros y se lee igual en todos los backends. La razón de que
esté exportada es que el sustituto obvio es un `Vec` vacío, y en una API de
filtros `vec![]` significa *ningún filtro* — lo contrario de para lo que existe
la rama.

---

## Montaje

Compón el router del ViewSet en tu app. Un solo inquilino, pool estático:

```rust
let api = urls::api()
    .merge(PostViewSet::router("/api/posts", pool.clone()))                          // macro
    .merge(ViewSet::for_model(Author::SCHEMA, &["id", "name"]).router("/api/authors", pool.clone())); // builder
```

Multi-inquilino (sin pool capturado — cada petición resuelve su conexión de
inquilino):

```rust
let api = urls::api()
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).tenant_router("/api/posts"));
```

`make:api_routes <app>` genera una `api()` por app que reúne estas líneas
`.merge(...)`. Recibe el pool, así que móntala desde `main.rs` con
`.nest_with("/api", |pool| myapp::<app>::api_routes::api(pool))`; la de
`--tenant` no recibe ninguno y se une en `urls.rs`.

---

## Soporte de backends

- **El builder + `router` / `tenant_router`** es **tri-dialecto** —
  PostgreSQL, SQLite y MySQL — y es la ruta recomendada.
- **El `router(prefix, pool)` de la macro derive** recibe `impl Into<rustango::sql::Pool>`
  — un `PgPool`, `MySqlPool`, `SqlitePool` o el enum `Pool`. No es exclusivo de
  Postgres.
- **La entrada + salida del serializador** funciona en **los tres backends**
  (el renderizado por fila es tri-dialecto).
- El filtrado, la búsqueda, la ordenación, los tres modos de paginación, los
  permisos, el throttling y la creación masiva funcionan todos en los backends
  soportados en la ruta del builder.

---

## Pruébalo

El flujo de principio a fin de arriba refleja el ejemplo compilable
`getting_started_blog` (Pasos 12–13 de la [guía de primeros pasos](getting-started.md)).
Las propias pruebas en vivo del framework bajo `crates/rustango/tests/viewset_*.rs`
son la referencia ejecutable más completa — incluidas las pruebas de
entrada/salida del serializador. Corren sobre SQLite en memoria pero necesitan los
feature flags correspondientes, p. ej.:

```bash
cd crates/rustango
cargo test --features sqlite,tenancy --test viewset_serializer_render_sqlite_live
cargo test --features sqlite,tenancy --test viewset_serializer_input_sqlite_live
cargo test --features sqlite,tenancy --test viewset_sqlite_live
```

---

## Véase también

- [Serializadores](serializers.md) — da forma al JSON que un ViewSet envía y valida.
- [Vistas HTML](html-views.md) — la contraparte renderizada en el servidor de esta API JSON.
- [OpenAPI](openapi.md) — genera una especificación + Swagger UI a partir de tus ViewSets.
- [URLs y enrutamiento](urls.md) — compón routers de ViewSet en tu app.
