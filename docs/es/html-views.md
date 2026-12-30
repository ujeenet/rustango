# Vistas HTML — páginas renderizadas en el servidor

Una vista HTML convierte un modelo en **páginas web renderizadas en el servidor** — una
página de listado, una página de detalle y formularios de creación/edición/borrado — a partir de
una sola declaración. Es la **hermana de los [ViewSets](viewsets.md)**: donde un ViewSet emite JSON
para clientes de API, una vista HTML emite una página renderizada para un navegador. Ambas se
construyen a partir del mismo `#[derive(Model)]`, y puedes servir un modelo de *ambas* formas a la
vez.

Cada tipo de vista (`ListView`, `DetailView`, `CreateView`, `UpdateView`,
`DeleteView`) cubre un caso estándar y renderiza mediante plantillas
[Tera](https://keats.github.io/tera/).

[![Vistas HTML en Rustango: un modelo alimenta ListView, DetailView y CreateView/UpdateView/DeleteView, cada una renderizando una plantilla Tera en una página renderizada en el servidor](../img/html-views.png)](../img/html-views.png)

> **¿Nuevo con algún término aquí?** Si *modelo*, *plantilla*, *router* o *renderizado en el
> servidor* no te resultan familiares, el [glosario](glossary.md) explica cada uno en lenguaje
> sencillo.

> **Fuente:** `rustango::templates::views` (`ListView`, `DetailView`, `CreateView`,
> `UpdateView`, `DeleteView`, `TemplateView`, `RedirectView`) — tras la
> característica `template_views` (activada por defecto).
>
> **Versión ejecutable:** el ejemplo API-vs-HTML de abajo está fijado por el
> test del framework
> [`html_and_api_contrast_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/html_and_api_contrast_sqlite_live.rs)
> (`cargo test -p rustango --features sqlite --test html_and_api_contrast_sqlite_live`).
> Las vistas individuales están cubiertas por `template_view.rs` y
> `template_views_context_object_name_sqlite_live.rs`.

## Tabla de contenidos

- [Vistas de API vs vistas HTML — ¿cuál quieres?](#vistas-de-api-vs-vistas-html--cuál-quieres)
- [Las cinco vistas de modelo](#las-cinco-vistas-de-modelo)
- [ListView](#listview) · [DetailView](#detailview)
- [CreateView, UpdateView, DeleteView](#createview-updateview-deleteview)
- [Enlaces entre páginas: URLs con nombre](#enlaces-entre-páginas-urls-con-nombre)
- [El contexto de Tera](#el-contexto-de-tera) · [Filtros y comprobaciones de plantillas](#filtros-y-comprobaciones-de-plantillas)
- [TemplateView y RedirectView](#templateview-y-redirectview)
- [Mono-inquilino vs multi-inquilino](#mono-inquilino-vs-multi-inquilino)
- [Servir un modelo de ambas formas](#servir-un-modelo-de-ambas-formas)
- [Páginas de error](#páginas-de-error)
- [Ayudas para páginas: mensajes flash, CSV y archivos SEO](#ayudas-para-páginas-mensajes-flash-csv-y-archivos-seo)
- [Véase también](#véase-también)

---

## Vistas de API vs vistas HTML — ¿cuál quieres?

Esta es la primera decisión. Ambas convierten un modelo en endpoints; difieren en
*qué sale* y *quién llama*.

| | **Vista de API** — [ViewSet](viewsets.md) | **Vista HTML** — esta guía |
|---|---|---|
| Módulo | `rustango::api::viewset` | `rustango::templates::views` |
| Devuelve | **datos JSON** | una **página HTML renderizada en el servidor** |
| Pensada para | SPAs, apps móviles, otros servicios | navegadores, sitios renderizados en el servidor, CRUD tipo admin |
| Una «creación» | `POST` JSON → `201` + el nuevo objeto | `POST` de un formulario → redirección `303` a una página de éxito |
| Ante una entrada inválida | `422` + un mapa de errores JSON indexado por campo | vuelve a renderizar el formulario con los errores mostrados |
| Lee un listado como | un sobre JSON paginado | una `<table>`/bucle en tu plantilla |
| Habitualmente autenticada con | tokens / JWT / claves de API | cookies de sesión |

No tienes que elegir globalmente — elige por recurso, y puedes montar **ambas
sobre el mismo modelo** (ver [abajo](#servir-un-modelo-de-ambas-formas)). Reglas generales:

- Construyes un **backend JSON** para un framework de frontend o app móvil → ViewSet.
- Construyes un **sitio renderizado en el servidor** (el servidor devuelve páginas HTML) → vistas
  HTML.
- Necesitas ambas (una API pública *y* páginas CRUD internas) → monta ambas.

> ¿Buscas el lado JSON? Tiene su propia inmersión: [ViewSets — APIs REST
> CRUD](viewsets.md).

---

## Las cinco vistas de modelo

Cada vista es `for_model(SCHEMA)` más un `.router(prefix, tera, pool)`. Montarlas en el mismo
`prefix` (digamos `/posts`) da el conjunto clásico de URLs CRUD:

| Vista | Renderiza | Rutas montadas | Plantilla por defecto |
|---|---|---|---|
| [`ListView`](#listview) | un listado paginado | `GET <prefix>` | `<table>_list.html` |
| [`DetailView`](#detailview) | una fila | `GET <prefix>/{pk}` | `<table>_detail.html` |
| [`CreateView`](#createview-updateview-deleteview) | un formulario de nuevo registro | `GET`/`POST <prefix>/new` | `<table>_form.html` |
| [`UpdateView`](#createview-updateview-deleteview) | un formulario de edición rellenado | `GET`/`POST <prefix>/{pk}/edit` | `<table>_form.html` |
| [`DeleteView`](#createview-updateview-deleteview) | una página de confirmación | `GET`/`POST <prefix>/{pk}/delete` | `<table>_confirm_delete.html` |

`<table>` es el nombre de la tabla del modelo, así que un `Post` (tabla `posts`) busca
`posts_list.html`, `posts_detail.html`, y así sucesivamente. Reemplaza cualquiera de ellas con
`.template("my_name.html")`.

### Quién puede usar una vista

Una vista de modelo no se monta hasta que dices quién puede usarla, así ninguna
página sale abierta por accidente. Llama a una de estas en cada vista:

| Llamada | Quién entra |
|---|---|
| `.allow_anonymous()` | cualquiera que llegue al router; pon tu propia capa de auth delante si hace falta ([ejemplo](getting-started.md#paso-14-registro-inicio-de-sesión-y-autenticación-jwt)) |
| `.login_required()` | cualquier usuario con sesión; los demás reciben `401` |
| `.permissions(&["posts.change"])` | un usuario con sesión que tenga cada codename; los superusuarios pasan |
| `.permissions_for_model()` | el codename del modelo: `view` para List y Detail, `add`, `change`, `delete` para las vistas de escritura |

Las tres últimas requieren la feature `tenancy` y van en `.tenant_router(..)`:
allí el usuario viene de `require_auth` / `optional_auth` o de la cookie de
sesión y debe pertenecer a ese tenant. En un `.router(prefix, tera, pool)` con
pool fijo solo cuenta un usuario que tu propia capa de auth de base única puso
en la petición; el usuario de un tenant recibe `403`. Con
`permissions_for_model()`, un `ListView` con `.bulk_actions(true)` necesita
`view`, `change` y `delete` para su POST. Para enviar a los visitantes anónimos a
una página de login en vez de un `401`, envuelve el router en `auth::decorators::login_required("/login")`.

Las vistas aplican las mismas reglas de fila que un ViewSet: los scopes
`register_queryset_scope!` acotan cada lectura y escritura, y el hook `view`
oculta filas (`404` en las páginas de detalle, edición y borrado; fuera de
listas, acciones masivas y nombres de FK mostrados). Los hooks `add`, `change` y
`delete` rechazan con un `403`, juzgados sobre la fila bloqueada en la
transacción de escritura, y una creación o edición cuya fila saldría de los
scopes o del hook `view` es un `403` que no escribe nada. Un `delete_selected` que incluye una fila
rechazada es un `403` entero. Un formulario no puede apuntar una FK a una fila
que los scopes o el hook `view` del destino ocultan (error de formulario). Una
lista revisa como máximo `view_hook_scan_cap` filas (2 000 por defecto) con el
hook `view`; por encima, la página es un `400`.

---

## ListView

Una página de listado paginado. Tú proporcionas una plantilla que itera sobre `object_list`;
la vista gestiona la paginación, el orden, el filtrado y la búsqueda a partir de los parámetros de
consulta.

```rust
use rustango::templates::views::ListView;
use std::sync::Arc;

// Escapes every template, not only `.html` ones.
let tera = rustango::templates::extensions::html_tera_from_glob("templates/**/*")?;
let app = ListView::for_model(Post::SCHEMA)
    .page_size(20)                       // rows per page (?page=N to navigate)
    .order_by("published_at", true)      // default sort, true = DESC
    .filter_fields(&["status", "author_id"])  // ?status=published
    .filter_json_paths(&[("meta__lang", JsonAs::String)])  // ?meta__lang=en, solo exacto
    .search_fields(&["title", "body"])        // ?search=rust
    .allow_anonymous()                        // a public page
    .router("/posts", Arc::new(tera), pool);
```

Un `posts_list.html` correspondiente — fíjate en `object_list` y en las variables de paginación
que la vista estampa por ti:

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

`prev_page_url` y `next_page_url` son cadenas de consulta como `?page=2&search=rust`. Conservan la búsqueda, los filtros, `?ordering=` y `?page_size=`, y no se establecen cuando esa página no existe. Úsalas en lugar de escribir `?page=` tú mismo: un enlace escrito a mano pierde los filtros cuando el lector cambia de página.

`post-detail` es un nombre de ruta; consulta [Enlaces entre páginas](#enlaces-entre-páginas-urls-con-nombre).

`?page=`, `?status=` y `?search=` funcionan igual que en un listado
ViewSet — la diferencia es puramente que el resultado es una página renderizada en lugar de un
sobre JSON. Usa `.context_object_name("posts")` si prefieres iterar sobre `posts` en vez de sobre
`object_list` en la plantilla.

El tamaño de página es 20 por defecto. Un cliente puede pedir `?page_size=N`,
limitado por `.max_page_size(n)` (100 por defecto); una página más allá de la fila `.max_offset(n)` (10 000 por defecto, `0` quita el límite) responde 400. `.bulk_actions(true)` hace que
la lista acepte un POST con un campo `action` y las pk elegidas:
`delete_selected` viene incluida, `.action(...)` añade las tuyas, y
`.with_delete_confirmation(true)` muestra antes una página de confirmación.
`.with_fk_display(true)` añade un valor `<column>_display` por cada clave foránea,
con una consulta extra por columna FK y por página.

**`?ordering=` es la excepción.** La lista permitida de un `ListView` empieza *vacía*, así
que el parámetro se ignora hasta que nombras tú las columnas ordenables:

```rust
fn post_list() -> ListView {
    ListView::for_model(Post::SCHEMA)
        .allow_anonymous()
        .ordering_fields(&["title", "published_at"])
}
```

Sin esa llamada la lista vuelve al `.order_by(...)` del builder, o a PK-ASC para que la
paginación siga siendo determinista. Solo se acepta una columna, con un `-` inicial
para orden descendente.

---

## DetailView

Una fila, buscada a partir de la URL. Por defecto coincide con la clave primaria
(`/posts/42`); apúntala a otra columna con `.lookup_field("slug")` para URLs bonitas
(`/posts/my-first-post`). Una fila ausente es un `404`.

```rust
use rustango::templates::views::DetailView;

let app = DetailView::for_model(Post::SCHEMA)
    .lookup_field("slug")          // GET /posts/{slug} instead of /posts/{id}
    .allow_anonymous()
    .router("/posts", Arc::new(tera), pool);
```

La plantilla recibe la fila como `object`:

```html
<h1>{{ object.title }}</h1>
<p>{{ object.body }}</p>
<small>by author #{{ object.author_id }}</small>
```

---

## CreateView, UpdateView, DeleteView

El lado de escritura. Cada una gestiona un `GET` (renderizar un formulario / página de
confirmación) y un `POST` (hacer el trabajo, luego **redirigir**). La redirección-tras-POST es el
patrón estándar **Post/Redirect/Get** — evita que un refresco del navegador vuelva a enviar.

**CreateView** — `GET /posts/new` renderiza un formulario vacío; `POST /posts/new`
inserta la fila y hace un `303` a `success_url`:

```rust
use rustango::templates::views::CreateView;

let app = CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"])
    .success_url("/posts")         // where to send the browser after a save
    .permissions_for_model()       // `posts.add`
    .tenant_router("/posts", Arc::new(tera));
```

La lista de campos es obligatoria. Es la lista blanca de escritura: el formulario
muestra solo esos campos y cualquier otra clave enviada (por ejemplo `id=1`)
se ignora. En UpdateView, un campo listado que no llega conserva su valor; solo un
`bool` pasa a `false`, porque una casilla sin marcar no envía nada. En CreateView,
un campo listado con default de columna que no llega recibe ese default.

**Cada campo listado es entrada del usuario.** Aquí el navegador envía
`author_id`, así que cualquiera puede publicar en nombre de otro. CreateView aún
no puede fijar un campo en el servidor: para un campo que decide el servidor (el
autor con sesión), escribe tu propio handler. El [ejemplo de una sola base de datos](#páginas-en-una-app-de-una-sola-base-de-datos) de abajo muestra uno.

La plantilla del formulario (`posts_form.html`) se comparte con UpdateView. `is_update`
distingue las dos, y **`form`** transporta tanto los campos como cualquier mensaje de
validación:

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

Una escritura que la base de datos rechaza (una columna NOT NULL que el formulario omite, un CHECK) es un error de todo el formulario en `form.errors.__all__`, no en un campo; muéstralo, o la página vuelve sin ningún mensaje.

Aquí hay dos cosas fáciles de equivocar. `form.errors` asocia un nombre de campo a **una
cadena**, no a una lista — aplicarle `join` es un error. Y no existe una variable `errors` de
nivel superior; iterar sobre una es un fallo de renderizado de Tera, así que la página
devuelve 500 en lugar de mostrar el mensaje.

`{{ csrf_input | safe }}` necesita el filtro: `html_tera` autoescapa todas las plantillas, así que sin él el
token se renderiza como texto y todo POST es rechazado.

Un formulario que sube un archivo es `multipart/form-data`, y `{{ csrf_input | safe }}` solo se rechaza ahí con `403`: `_csrf` solo se lee de cuerpos urlencoded. Envía el token en la cabecera `X-CSRF-Token` (`fetch`, o `hx-headers` con HTMX); consulta [Seguridad](security.md#protección-contra-csrf).

**Validación.** Las reglas del esquema (tipo, `max_length`, NOT NULL…) se aplican
automáticamente. Añade las tuyas con un validador de closure — ante un `Err`, el formulario
se vuelve a renderizar con los mensajes y un estado `422` en lugar de guardar:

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

También puedes reutilizar los validadores de una estructura `#[derive(Form)]` con `.form::<F>()`
(solo validación por ahora — ver la documentación de la API).

**UpdateView** — `GET /posts/{pk}/edit` renderiza el mismo formulario rellenado desde la
fila (`object` está poblado, `is_update` es `true`); `POST` actualiza y hace un `303`.

```rust
use rustango::templates::views::UpdateView;

UpdateView::for_model(Post::SCHEMA, &["title", "body"])
    .success_url("/posts")
    .permissions_for_model()       // `posts.change`
    .tenant_router("/posts", Arc::new(tera));
```

**DeleteView** — `GET /posts/{pk}/delete` renderiza una página de confirmación
(`posts_confirm_delete.html`, con `object`); `POST` borra y hace un `303`.

```rust
use rustango::templates::views::DeleteView;

DeleteView::for_model(Post::SCHEMA)
    .success_url("/posts")
    .permissions_for_model()       // `posts.delete`
    .tenant_router("/posts", Arc::new(tera));
```

Monta las cinco en el mismo prefijo y tienes un CRUD HTML completo:

```rust
let app = axum::Router::new()
    .merge(ListView::for_model(Post::SCHEMA).allow_anonymous().tenant_router("/posts", tera.clone()))
    .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous().tenant_router("/posts", tera.clone()))
    .merge(CreateView::for_model(Post::SCHEMA, &["title", "body", "author_id"]).permissions_for_model().success_url("/posts").tenant_router("/posts", tera.clone()))
    .merge(UpdateView::for_model(Post::SCHEMA, &["title", "body"]).permissions_for_model().success_url("/posts").tenant_router("/posts", tera.clone()))
    .merge(DeleteView::for_model(Post::SCHEMA).permissions_for_model().success_url("/posts").tenant_router("/posts", tera));
```

### Páginas en una app de una sola base de datos

Los ejemplos de Create, Update y Delete de arriba usan `.permissions_for_model()` y `.tenant_router(..)`, que necesitan la feature `tenancy`. Una app con una sola base de datos monta las mismas vistas con `.router(prefix, tera, pool)`. En una app `Cli`, los dos argumentos salen de aquí:

- **El pool.** `Cli::nest_with` y `Cli::try_nest_with` llaman a tu función con el pool que abrió el servidor, así que verbos como `dbmigrate make` siguen funcionando sin base de datos.
- **El Tera.** Constrúyelo una vez con `html_tera_from_glob`. El glob es relativo a la carpeta donde se ejecuta la app, así que pon `templates/` en la raíz del proyecto, junto a `Cargo.toml`. El Dockerfile generado copia `migrations/` y `config/` pero no `templates/`: añade `COPY templates /app/templates`.

Esto es una página de lista, una de detalle y un formulario de «nueva entrada» con su propio handler, en `src/urls.rs`. Las vistas de lista y de detalle son públicas. La ruta del formulario tiene delante el guardián del Paso 14, así que el handler puede leer al usuario con sesión; el autor sale de ese usuario:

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

El formulario, `templates/posts_new.html`:

```html
<form method="post">
  {{ csrf_input | safe }}
  <input name="title" required maxlength="200">
  <textarea name="body" required></textarea>
  <button>Create</button>
</form>
```

Añade una línea a la cadena `Cli` en `src/main.rs`. Las páginas responden en `/blog/posts`; `posts_list.html` y `posts_detail.html` están en `templates/`, junto al formulario:

```rust
.try_nest_with("/blog", urls::pages)
```

- Un handler escrito a mano no tiene `csrf_input` hasta que llama a `stamp_into_context`, y debe devolver la cookie que esa llamada entrega. El POST lo comprueba la capa CSRF (`Cli::with_csrf()`, feature `csrf`).
- `require_user_for_writes` es el guardián de token Bearer del Paso 14, así que sirve a un cliente que puede poner una cabecera (`fetch`, HTMX). Un formulario de navegador normal no envía token: para esos, pon tu inicio de sesión por sesión delante de la ruta ([Sesiones](auth-sessions.md)) y lee al usuario de la petición de la misma forma.

---

## Enlaces entre páginas: URLs con nombre

Las páginas de un modelo se enlazan entre sí: la lista con cada fila, una fila
con sus páginas de edición y borrado, un formulario guardado con la fila nueva.
Dale un nombre a cada página una sola vez con `register_url!`, junto a las
vistas, y construye cada enlace a partir del nombre. Si cambias un prefijo, todos
los enlaces lo siguen. [Nombres de URL y reverse](urls.md) describe la API
completa.

```rust
use rustango::register_url;

register_url!("post-list", "/posts");
register_url!("post-create", "/posts/new");
register_url!("post-detail", "/posts/{id}");
register_url!("post-update", "/posts/{id}/edit");
register_url!("post-delete", "/posts/{id}/delete");
```

`register_url!` solo nombra un patrón; no monta ninguna ruta. Mantén los
patrones iguales al prefijo que pasas a `.router(...)`.

**En los templates**, `url(name=..., <param>=...)` construye el enlace.
`html_tera()` ya tiene la función. La página de lista:

```html
<a href="{{ url(name='post-create') }}">New post</a>
{% for post in object_list %}
  <a href="{{ url(name='post-detail', id=post.id) }}">{{ post.title }}</a>
{% endfor %}
```

La página de detalle y la confirmación de borrado:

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

**Después de guardar**, `success_url` también acepta un nombre. Una creación
puede llevar al navegador a la página de la fila nueva:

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

Cómo se lee `success_url`:

- Una ruta del mismo sitio (`/posts`, `/posts/{pk}`) se usa como ruta, igual que
  antes. Todo lo demás es un nombre de ruta.
- Los parámetros del nombre se rellenan desde la fila. `{pk}` es la clave
  primaria, y también `{id}` (o el campo `id`, si el modelo lo tiene). Cualquier
  otro `{campo}` toma el valor de ese campo en la fila guardada, solo al crear:
  después de una edición o un borrado solo se conoce la clave primaria.
- Los valores se codifican con porcentajes, así que una `/` en un valor se queda
  en su segmento.
- Con `tenant_router`, un nombre da su patrón registrado tal cual: no se añade
  ningún prefijo de inquilino. Eso encaja con la resolución por host o
  subdominio. Con prefijo de ruta, usa en su lugar una ruta relativa como
  `./{pk}`.

Los errores fallan en modo cerrado. El navegador nunca recibe un nombre sin
resolver como `Location`:

| Problema | Se detecta | Resultado |
|---|---|---|
| El nombre no está registrado (una errata, o una URL externa como `https://…`) | al construir el router | panic que nombra la vista y el nombre |
| Un parámetro no coincide con ningún campo (`{slug}` en un modelo sin `slug`) | al construir el router | panic |
| Un parámetro distinto de `{pk}` / `{id}` en `UpdateView` o `DeleteView` | al construir el router | panic |
| Un parámetro está vacío (NULL) en la fila guardada | después del insert | 500 registrado, sin `Location`; la fila queda guardada |
| La URL rellenada sale del sitio (un valor `{*rest}` que empieza por `/`) | después de la escritura | 500 registrado, sin `Location` |
| Un nombre con parámetros en un modelo con clave primaria compuesta | al construir el router | panic |
| Una llamada `url(...)` incorrecta en un template (nombre desconocido, falta un parámetro) | al renderizar la página | 500 registrado |

---

## El contexto de Tera

Cada vista estampa un contexto consistente para que las plantillas se porten limpiamente entre
ellas:

| Vista | Variables disponibles en la plantilla |
|---|---|
| `ListView` | `object_list` (las filas de la página), `page`, `page_size`, `total`, `total_pages`, `has_next`, `has_prev`, `page_marks`, `prev_page_url` / `next_page_url`, `ordering`, `filters`, `search` (and `bulk_actions` when on) |
| `DetailView` | `object` (la fila) |
| `CreateView` | `form` (`.fields`, `.errors`), `is_create` (true), `is_update` (false) — **sin `object`** |
| `UpdateView` | `form` (`.fields`, `.errors`), `object` (los campos listados, la clave primaria y los `.context_fields()`), `pk`, `is_create` (false), `is_update` (true) |
| `DeleteView` | `object` (la fila a confirmar) |

Las filas se exponen como mapas planos indexados por nombre de columna (`{{ post.title }}`), con
el `NULL` de SQL como `null`, que se renderiza como texto vacío. Usa `.context_object_name("posts" / "post")` para
añadir un alias más amigable junto a `object_list` / `object`.

Cada entrada de `form.fields` lleva `name`, `column`, `ty`, `required`, `nullable`, `max_length` y
`value`. `form.errors` está indexado por nombre de campo y contiene un mensaje por campo, no
una lista. Cada vista estampa además `csrf_token` y `csrf_input`, y cada router de vista
rechaza un POST sin un token que coincida.

Una casilla y un string `blank` nunca son `required`, ni un campo con `default` en un
formulario de creación: enviado vacío, toma el default de la columna.

`CreateView` no estampa ningún `object`, así que `{{ object.title }}` en un formulario de
creación queda indefinido en lugar de vacío — usa `{{ field.value }}` de `form.fields`, que
está poblado en ambos casos.

### Filtros y comprobaciones de plantillas

Las plantillas se renderizan con Tera 2 (`rustango::templates::tera` lo reexporta).
`html_tera()` escapa todas las plantillas y ya incluye los filtros y funciones de
rustango (`url`, `querystring`, `localtime`, `json_encode`, `filesizeformat`,
`striptags`, `pluralize`, …) y todo filtro que registres con
`register_template_filter!`. `html_tera_from_glob(glob)` es lo mismo más tus archivos.

Tera comprueba cada nombre de filtro, función y test al cargar una plantilla, así que
un filtro debe existir antes que las plantillas. Registra los filtros de toda la app
con la macro:

```rust
use std::collections::HashMap;
use serde_json::Value;

fn shout(value: &Value, _args: &HashMap<String, Value>) -> rustango::templates::extensions::Result<Value> {
    Ok(Value::String(value.as_str().unwrap_or("").to_uppercase()))
}
rustango::register_template_filter!("shout", shout);
```

Un filtro que necesita estado en tiempo de ejecución (el traductor, un manifiesto de
assets) va primero en el valor de `html_tera()`; después llama a
`rustango::templates::extensions::load_glob(&mut tera, "templates/**/*")`.

`rustango::templates::default_filters::FILTERS` lista cada filtro incorporado por nombre de plantilla; `register_filters` los instala todos.

Tera 2 eliminó algunos filtros integrados de Tera 1 (`date`, `slice`, `urlencode`,
`slugify`, `json_encode`, …), renombró otros (`linebreaksbr` es `newlines_to_br`) y
usa argumentos con nombre (`default(value="")`, `truncate(length=20)`).
[UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lista todos los cambios. El `json_encode`
de rustango escapa `<`, `>` y `&`, así que `{{ data | json_encode | safe }}` dentro de un
`<script>` no puede cerrarlo.

`cargo run -- check --templates` carga tus plantillas sin base de datos e
imprime cada error de sintaxis y cada nombre desconocido con su archivo y línea
([manage check](manage.md#check---deploy)).

---

## TemplateView y RedirectView

Dos ayudantes sin modelo para las páginas que todo sitio tiene:

**TemplateView** — renderiza una plantilla estática con un contexto fijo (una página «acerca de»,
una landing page). Sin modelo, sin base de datos:

```rust
use rustango::templates::views::TemplateView;

let app = TemplateView::new("about.html")
    .context_value("title", "About us")
    .router("/about", Arc::new(tera));
```

**RedirectView** — una redirección permanente o temporal en una URL (para páginas movidas):

```rust
use rustango::templates::views::RedirectView;

let app = RedirectView::to("/posts").router("/old-posts");
```

Responde `302 Found`; `.permanent()` la convierte en `301`.

**FormView** — un formulario sin modelo. `FormView::<ContactForm>::for_form(handler)`
renderiza un formulario `#[derive(Form)]` en GET (plantilla `form.html` por defecto).
En POST valida y llama a tu handler async; `Ok(())` redirige con `303`, y
`Err(msg)` vuelve a renderizar el formulario. Una entrada no válida lo vuelve a
renderizar con `422`. Su contexto es `errors` (una lista por campo; los errores
generales bajo `__all__`) y `values`. Como en todas las vistas de aquí, `.success_url` es `/` por
defecto.

---

## Mono-inquilino vs multi-inquilino

Cada vista de modelo trae dos constructores de router — el mismo builder, elige el que
coincida con cómo tu app gestiona las conexiones a la base de datos:

- **`.router(prefix, tera, pool)`** — mono-inquilino; captura un pool en el momento del montaje.
  Los ejemplos de Create, Update y Delete de arriba usan `.tenant_router`; para una sola base de datos mira [Páginas en una app de una sola base de datos](#páginas-en-una-app-de-una-sola-base-de-datos).
- **`.tenant_router(prefix, tera)`** — multi-inquilino; resuelve una conexión por petición desde
  el extractor [`Tenant`](tenancy.md#cómo-una-petición-encuentra-su-tenant). Disponible con las características
  `template_views` + `tenancy`. Las plantillas se portan sin cambios entre ambos.

Esto refleja la división de ViewSet (`router` vs `tenant_router`).

---

## Servir un modelo de ambas formas

No estás limitado a una sola puerta de entrada. Monta una API JSON *y* páginas HTML sobre el
mismo modelo y pool — una API pública para clientes, páginas renderizadas en el servidor para
personas:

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

Ahora `GET /api/posts` devuelve el sobre JSON paginado y `GET /posts`
devuelve un listado HTML renderizado — las mismas filas, el mismo pool, dos formas. Esta
configuración exacta es lo que afirma el [test de respaldo](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/html_and_api_contrast_sqlite_live.rs).

---

## Páginas de error

Una capa convierte cada 4xx/5xx de tu app en una página para personas y deja en
paz a los clientes de API. Está **desactivada por defecto**; nada cambia hasta
que la activas. Necesita la feature `template_views`.

### Activarla

En el servidor multi-inquilino, la capa lo envuelve todo: tu API, el login del
inquilino, el admin del inquilino, la consola de operador y las capas propias
del framework.

```rust
use std::sync::Arc;
use rustango::http::error_pages::ErrorPagesLayer;

let tera = Arc::new(rustango::templates::extensions::html_tera_from_glob("templates/**/*.html")?);
let app = rustango::server::Builder::from_env().await?
    .api(my_app::urls::api())
    .error_pages(ErrorPagesLayer::new().templates(tera));
```

`AppBuilder::error_pages` hace lo mismo para una app de un solo pool. En un
router propio, móntala con `ErrorPagesRouterExt` y añade el fallback 404:

```rust
use rustango::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _};

let app = Router::new()
    .route("/projects", get(projects))
    .fallback(rustango::http::error_pages::not_found)
    .error_pages(ErrorPagesLayer::new().templates(tera.clone()));
```

Con `Cli` y un archivo de configuración, usa en su lugar la sección `[errors]`:

```toml
[errors]
enabled = true            # default false
templates = "templates"   # template root holding errors/404.html etc.; default "templates"
htmx_target = "#flash"    # HX-Retarget for htmx errors; default "#flash", "" sends none
```

Un directorio `templates` que no existe se omite sin aviso; uno que no se parsea
queda en el log. En ambos casos se usan las páginas integradas.

`cargo rustango new` escribe `[errors] enabled = true` en `config/default.toml`, así
que un proyecto nuevo tiene las páginas activadas. Los proyectos antiguos siguen sin
ellas hasta que añaden la sección.

### Qué recibe cada cliente

| Petición | Respuesta |
|---|---|
| Navegación del navegador (`Accept: text/html`, sin `HX-Request`) | Página HTML completa |
| htmx (`HX-Request`) | Fragmento HTML, más `HX-Retarget: <htmx_target>` y `HX-Reswap: innerHTML show:window:top` |
| Cualquier otro cliente (`fetch`, curl) | El cuerpo sin cambios; un cuerpo vacío recibe el mensaje como texto plano |
| JSON / problem+json | Sin cambios, salvo que lleve un `Message` y pregunte un navegador o htmx |
| `HEAD` | Sin cambios |
| Una respuesta marcada con `rustango::http::error_pages::KeepBody` | Sin cambios |

**También se reemplaza un cuerpo de error `text/html`**, salvo que la respuesta
lleve `KeepBody`: marca toda página de error HTML que construyas tú.

Solo se reemplazan cuerpos de texto (`text/plain`, `text/html`, ninguno) y JSON
con mensaje; imágenes y otros tipos pasan. Una respuesta vestida conserva su
estado y cabeceras (también `Retry-After`) y recibe `Vary: Accept, HX-Request`.

### Plantillas

Gana la primera plantilla que exista en tu Tera:

1. `errors/<code>.html`, p. ej. `errors/404.html`
2. `errors/4xx.html` o `errors/5xx.html`
3. `errors/default.html`
4. la página integrada

Los fragmentos htmx usan `errors/partial.html` y luego el fragmento integrado.
Una plantilla que falla al renderizar queda en el log y se usa la página
integrada; una página de error nunca vuelve vacía.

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

Contexto:

| Clave | Valor |
|---|---|
| `code` | El estado, p. ej. `404` |
| `title` | Un título corto por estado («Not found») |
| `message` | Qué salió mal, para el usuario (ver abajo) |
| `path` | La ruta de la petición |
| `user` | `{ username, is_superuser }` del usuario del inquilino con sesión, o null |
| `username`, `is_superuser` | Lo mismo, plano |
| `csrf_token`, `csrf_input` | Un token CSRF y su input oculto, con el nombre de cookie de tu capa CSRF. La cookie solo se pone si la plantilla los usa |
| `csp_nonce` | El nonce CSP de esta petición, o `""` |
| `brand_name`, `brand_logo_url`, `brand_css`, `theme_mode` | De `[brand]` |

`user` necesita la feature `tenancy` y un host de inquilino; en otro caso es
null. Las plantillas son por app: todos los inquilinos reciben las mismas.

### La página integrada

HTML autónomo: sin CDN, sin script, CSS inline con el nonce CSP de la petición,
los tokens de tema del admin (claro y oscuro). Con `[errors]` en los settings
muestra `[brand] name` y `logo_url`; `primary_color` y `theme_mode` fijan los
colores (necesitan la feature `tenancy`, cuyo código de marca reutiliza).
`ErrorPagesLayer::brand(&settings.brand)` hace lo mismo en código.

### El mensaje

Un handler le da palabras a la página con `rustango::http::error_pages::Message`, una
extensión de respuesta, o con `PageError`, que lleva uno:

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

Sin `Message`, un cuerpo 4xx `text/plain` de hasta 2 KiB es el mensaje (los
rechazos de axum, la comprobación CSRF); si no, el texto por defecto del estado.
La primera letra pasa a mayúscula.

Un 5xx nunca muestra su causa: la página usa el texto genérico, y
`PageError::server(e)` registra `e` y envía el mismo cuerpo opaco que cualquier
otro 5xx. Solo cuando `RUSTANGO_DISCLOSE_ERRORS` está definida una página 5xx
muestra su mensaje o su cuerpo — la misma regla que para cualquier cuerpo 5xx
del framework.

`PageError::forbidden(msg)` y `PageError::new(status, msg)` cubren otros
estados. `ErrorPagesLayer::htmx_swap(..)` cambia el valor de `HX-Reswap`.

### Qué cubre

Montada con `Builder::error_pages` (o `[errors]`), la capa queda dentro de las
cabeceras de seguridad y fuera de todo lo demás, así que viste:

- rutas y hosts desconocidos (404), y los 405;
- el 500 del panic guard;
- el 403 de la capa CSRF, con su motivo;
- las guardas `login_required_or_401` / `*_or_403` (401, 403);
- el límite de cuerpo (413), el timeout de petición (504), el rate limit y el throttle de login (429);
- los rechazos de axum (400, 415, 422);
- las denegaciones y 404 del admin del inquilino, y las rutas desconocidas de la consola de operador.

Las páginas con sus propios controles conservan su aspecto: toda página de
error HTML del admin, del admin de tenant, de la consola de operador y de las
vistas genéricas, como un formulario mostrado de nuevo con su error, la página
«admin access required» (tiene un formulario para cerrar sesión) y la página
«table not migrated». Marca tus propias respuestas con `KeepBody` para hacer lo
mismo.

### Migrar desde un middleware de errores escrito a mano

Una app que tenía su propio middleware `error_pages` puede borrar:

- el middleware (`from_fn(error_pages)`) y su `.fallback(not_found)`;
- su tabla de títulos/mensajes: `rustango::http::error_pages::error_words` es la misma tabla;
- su extensión de mensaje privada: devuelve `PageError` o `Message`;
- el clonado de cabeceras/extensiones que hacía para poner el CSRF y encontrar al usuario.

Conserva `templates/error.html` como `templates/errors/default.html` y la alerta
htmx como `templates/errors/partial.html`; las claves del contexto son las mismas.

---

## Ayudas para páginas: mensajes flash, CSV y archivos SEO

Piezas pequeñas que casi todo sitio necesita tarde o temprano. Cada una es una función simple o una capa que tú conectas; nada se monta por ti.

### Mensajes flash

Un mensaje flash es una nota que se muestra una sola vez, como «Guardado.» El handler la guarda en una cookie firmada y redirige; la página siguiente la lee y la borra. Gracias a la firma, un visitante no puede escribir la suya.

```rust
use rustango::http::messages;

const SECRET: &[u8] = b"load this from your secret store";

// After a save: stage the message and redirect, in one call.
async fn save(headers: axum::http::HeaderMap) -> axum::response::Response {
    messages::redirect_with_success(SECRET, &headers, "Saved.", "/items")
}
```

`redirect_with_info`, `redirect_with_warning` y `redirect_with_error` hacen lo mismo en otros niveles. En la página que los muestra, `stamp_into_context(SECRET, &headers, &mut ctx)` pone una lista `messages` en el contexto de Tera y devuelve la cookie que la borra. Envía esa cookie de vuelta, o las notas salen dos veces:

```html
{% for msg in messages %}
  <div class="message message--{{ msg.level }}">{{ msg.body }}</div>
{% endfor %}
```

La cookie es `HttpOnly` y `SameSite=Lax`, pero no `Secure`. No pongas secretos en el texto del mensaje y termina TLS delante de la app.

### Descargas CSV

`CsvResponse` hace que el navegador muestre el cuadro «Guardar como». Construye el cuerpo con `csv_from_json_rows`, que entrecomilla los campos y además neutraliza las celdas que empiezan por `=`, `+`, `-` o `@`, para que una hoja de cálculo no las ejecute como fórmulas.

```rust
use rustango::http::csv_response::CsvResponse;
use rustango::text::csv::csv_from_json_rows;
use serde_json::json;

async fn export() -> CsvResponse {
    let rows = vec![json!({"id": 1, "name": "Alice"}), json!({"id": 2, "name": "Bob, Jr."})];
    CsvResponse::new(csv_from_json_rows(&["id", "name"], &rows)).filename("users.csv")
}
```

`.inline()` muestra el archivo en el navegador. `CsvResponse` necesita la feature `admin`; `CsvWriter` (`headers`, `row`) siempre está.

### Sitemaps y feeds

Estas dos solo construyen el texto XML. Tú añades la ruta y pones el `Content-Type` (`application/xml` para un sitemap, `application/rss+xml` o `application/atom+xml` para un feed).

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

Un sitio con muchas páginas divide el sitemap: `render_sitemap_index` escribe el archivo índice que apunta a las partes. Usa URL completas; los rastreadores rechazan las relativas.

### Páginas planas y redirecciones

Para páginas «Acerca de» y «Privacidad» que nunca cambian, rellena un `FlatPageMap` y monta `flatpages_middleware`. Para URL retiradas, rellena un `RedirectMap` y monta `redirects_middleware`. Ambos comparan la ruta exacta y dejan pasar cualquier otra petición.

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

`add_permanent` envía un `301`, `add` un `302`. Una petición que no sea GET ni HEAD recibe `308` o `307`, así que su cuerpo se conserva. La query string se mantiene. El cuerpo de una página plana se envía tal cual, así que nunca pongas texto de usuario sin escapar, y construye el mapa de redirecciones solo con valores que controlas: un destino que viene de un visitante es una redirección abierta.

---

## Véase también

- [ViewSets — APIs REST CRUD](viewsets.md) — la contraparte JSON/API, en profundidad.
- [Admin](admin.md) — el admin autogenerado se construye sobre estas mismas vistas.
- [URLs y enrutamiento](urls.md) — cómo componer estos routers en tu app.
- [Serializadores](serializers.md) — da forma al JSON cuando tomas la ruta de la API.
