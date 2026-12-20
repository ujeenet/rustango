# El panel de administración

> **Vídeo de demostración:** [El panel de administración en 8 minutos](https://www.youtube.com/watch?v=JYdRTRmiBA0) (en inglés): dos modelos con un bloque admin, migraciones y datos de demo, inicio de sesión, filtros, un error de formulario corregido y guardado, una acción masiva y un panel para el personal con menos permisos.

**Rustango** genera una interfaz de administración completa a partir de tus modelos —
un backoffice listo para explorar y editar tus datos, pero con
**cero código repetitivo por modelo**. Añade `#[derive(Model)]`, monta el admin una
vez, y cada modelo obtiene una vista de lista con búsqueda, filtros, ordenación,
paginación y acciones masivas; un formulario de creación/edición agrupado en conjuntos
de campos; edición inline de hijos; un registro de auditoría por fila; y una referencia
de modelos en vivo. Todo lo que sigue se configura de forma declarativa en un bloque
`admin(...)` sobre el derive, o con un puñado de métodos del `Builder` y macros de
registro a nivel de módulo.

[![El admin autogenerado: una lista de entradas con facetas de filtro, búsqueda, acciones masivas y paginación — todo desde un solo bloque `admin(...)`](../img/admin.png)](../img/admin.png)

> **Fuente:** `rustango::admin` (las opciones del derive `admin(...)`, la API del
> `Builder` y las macros de registro) — tras la característica `admin` (activada por
> defecto).
>
> **Versión ejecutable:** cada característica de esta página se ejercita en un ejemplo
> probado y compilable en
> [`crates/rustango/examples/admin_demo`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/admin_demo).
> Las capturas de esta página provienen de ese ejemplo. Si un fragmento parece extraño,
> compáralo con él.

> **¿Un término aquí es nuevo para ti?** *model*, *fieldset*, *audit trail* — consulta el
> [glosario](glossary.md).

---

## Tabla de contenidos
- [Montarlo](#montarlo) · [La página de inicio](#la-página-de-inicio)
- [Configurar un modelo: el bloque `admin(...)`](#configurar-un-modelo-el-bloque-admin)
- [La vista de lista](#la-vista-de-lista) — columnas, búsqueda, filtros, jerarquía de fechas, ordenación, paginación
- [El formulario de cambio](#el-formulario-de-cambio) — conjuntos de campos, widgets, edición de FK, campos precompletados y de solo lectura
- [Inlines](#inlines) · [Acciones masivas](#acciones-masivas) · [Registro de auditoría](#registro-de-auditoría)
- [Columnas calculadas y filtros personalizados](#columnas-calculadas-y-filtros-personalizados)
- [Vistas, querysets y permisos personalizados](#vistas-querysets-y-permisos-personalizados)
- [Autenticación](#autenticación) · [Acceso de staff](#acceso-de-staff) · [Temas y marca](#temas-y-marca)
- [Referencia del `Builder`](#referencia-del-builder) · [Referencia de rutas](#referencia-de-rutas)
- [La referencia de modelos (`__docs`)](#la-referencia-de-modelos) · [Prueba el ejemplo](#prueba-el-ejemplo)

---

## Montarlo

> **El admin está abierto por defecto.** Descubre y sirve *todos* los modelos
> automáticamente — listar, crear, editar, eliminar — sin autenticación hasta que la
> añadas. No lo expongas públicamente antes de conectar el inicio de sesión: consulta
> [Autenticación](#autenticación) más abajo.

El admin es un `axum::Router` que construyes a partir de un pool de base de datos y
anidas bajo una ruta:

```rust
use rustango::admin;

let admin_router = admin::Builder::new(pool.clone())
    .title("Admin Demo")
    .subtitle("rustango auto-admin showcase")
    .admin_prefix("/admin")          // MUST match the nest path below
    .build();

let api = axum::Router::new().nest("/admin", admin_router);
```

El auto-admin descubre cada `#[derive(Model)]` de tu binario **automáticamente** a
través del registro `inventory` — no registras los modelos uno por uno. Abre
`http://localhost:8080/admin` y aparecen agrupados en la barra lateral.

> **`admin_prefix` debe coincidir con la ruta de anidamiento.** El admin construye sus
> enlaces y acciones de formulario a partir de `admin_prefix` (por defecto `/__admin`).
> Si anidas en `/admin` pero dejas el prefijo por defecto, cada enlace devuelve 404.
> Ajústalos al mismo valor.

> **Vincular el registro.** El registro de inventory solo se vincula al binario final si
> los tipos de modelo se referencian en algún lugar. Un crate de biblioteca cuyos
> modelos no se usan de otro modo puede necesitar un empujón con
> `let _ = std::any::type_name::<Post>();` en `main` (el ejemplo lo hace) — de lo
> contrario el enlazador los descarta y nunca aparecen.

### La página de inicio

La raíz del admin (`GET /<prefix>`) lista cada modelo registrado, agrupado por app, con
el nombre de tabla y el recuento de campos de cada modelo — más un feed de **Recent
actions** con los cambios auditados más recientes.

[![La página de inicio del admin: cada modelo registrado agrupado por app con recuentos de tabla y campos, y un feed de actividad de acciones recientes](../img/admin-home.png)](../img/admin-home.png)

---

## Configurar un modelo: el bloque `admin(...)`

Todo lo relativo a cómo aparece un modelo se establece en un bloque `admin(...)` sobre
el derive. Aquí tienes el `Post` de exhibición del ejemplo, que ejercita casi todos los
controles:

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

`display = "title"` (en el modelo, fuera de `admin(...)`) establece la etiqueta legible
que se usa allí donde se referencia una fila — columnas FK en las listas de otros
modelos, la miga de pan, el título de la página de detalle.

### Cada opción de `admin(...)`

| Clave | Ejemplo | Qué hace |
|---|---|---|
| `list_display` | `"id, title, status"` | Columnas mostradas en la lista, en orden. Las columnas FK renderizan el valor `display` del objetivo. Las columnas calculadas (ver abajo) pueden nombrarse aquí. Vacío = cada campo escalar. |
| `list_display_links` | `"id, title"` | Qué celdas de `list_display` enlazan a la página de detalle. Debe ser un subconjunto de `list_display`. |
| `list_filter` | `"status, author_id"` | Tarjetas de faceta en el panel derecho — valores distintos + recuentos, clic para filtrar. Funciona en columnas escalares y FK. |
| `search_fields` | `"title, body"` | Campos que coincide el cuadro de búsqueda `?q=` (`ILIKE`/`LIKE` insensible a mayúsculas). |
| `search_help_text` | `"Search by title"` | Leyenda renderizada junto al cuadro de búsqueda. |
| `ordering` | `"-published_at, id"` | Orden por defecto. Prefijo `-` = DESC; sin él = ASC. Varias claves separadas por comas. |
| `list_per_page` | `10` | Tamaño de página (por defecto 50). |
| `date_hierarchy` | `"published_at"` | Franja de desglose año → mes → día sobre la lista, en una columna Date/DateTime. |
| `fieldsets` | `"Content: title, body \| Meta: status"` | Agrupa el formulario de cambio en secciones con título. La barra vertical `\|` separa secciones, la coma separa campos; la leyenda `Title:` es opcional. |
| `actions` | `"publish, archive"` | Acciones masivas ofrecidas en el selector de acciones de la lista (cada una necesita un manejador registrado — ver [Acciones masivas](#acciones-masivas)). |
| `readonly_fields` | `"created_at"` | Campos renderizados como texto (sin entrada) en el formulario de cambio. |
| `raw_id_fields` | `"author_id"` | Campos FK editados mediante una entrada de id sin procesar + un enlace de búsqueda (bueno para tablas objetivo grandes). |
| `autocomplete_fields` | `"author_id"` | Campos FK editados mediante un autocompletado Ajax respaldado por el endpoint `__autocomplete` del objetivo. |
| `prepopulated_fields` | `"slug:title"` | Autocompleta un campo sluggificando otro mientras escribes (`target:source`; combina fuentes con `+`). |
| `list_select_related` | `"all"` / `"none"` / `"author_id"` | Controla el JOIN automático de columnas FK en la consulta de lista. `"all"` (por defecto) une cada FK; `"none"` lo desactiva; un CSV lo restringe a los FK nombrados. |
| `formfield_overrides` | `"status:textarea"` | Sobrescribe el widget de formulario de un campo (`field:widget`) — ver la [tabla de widgets](#widgets-de-formulario). |
| `actions_on_top` | `true` | Renderiza la barra de acciones masivas sobre la lista (por defecto `true`). |
| `actions_on_bottom` | `false` | Renderiza una segunda barra de acciones bajo la lista (por defecto `false`). |

---

## La vista de lista

`GET /<prefix>/<table>` renderiza la lista. A partir del único bloque `admin(...)` de
arriba obtienes columnas ordenables, un cuadro de búsqueda con texto de ayuda, las
tarjetas de faceta de estado/autor con recuentos en vivo, el desglose de fechas,
paginación a 10/página y el selector de acciones publish/archive.

**Filtrado.** Haz clic en cualquier valor de una tarjeta de faceta `list_filter` para
acotar la lista; el filtro activo se muestra como un chip con un enlace **clear**, y el
recuento de filas y los recuentos de facetas se actualizan. Los filtros, la búsqueda, la
ordenación y la jerarquía de fechas se componen todos en la cadena de consulta y pueden
combinarse. `?<field>=` solo funciona sobre una columna de `list_filter`, mostrada, FK o
padre de inline, nunca sobre una secreta, y `?<field>__isnull=1` lista las filas NULL,
`?<field>__isempty=1` las de texto vacío.

Una tarjeta de faceta muestra hasta 15 valores; el resto se agrupa en un enlace
"+N more" (`?facet_show_all=<field>`), que lista como máximo 200.

[![La lista de entradas filtrada por status=published: un chip de filtro activo, la faceta coincidente resaltada, el cuadro de búsqueda y el selector de acciones masivas](../img/admin-list-filtered.png)](../img/admin-list-filtered.png)

**Ordenación.** El orden de la lista proviene de la opción `ordering` del admin. Los
encabezados de columna no ordenan y `?sort=` se ignora.

**Paginación.** `list_per_page` establece el tamaño de página; navega con `?page=N`.
Una página más allá de la fila 100 000 (lista y registro de auditoría) responde 400; acota con búsqueda o filtros.
Para tablas muy grandes, regístralas con `Builder::skip_count_for([...])` para omitir el
`SELECT COUNT(*)` (el paginador muestra entonces "Page N" sin un total general); un
`?count=skip` por petición hace lo mismo de forma ad hoc. Esa tabla tampoco
muestra las facetas de `list_filter` ni los tramos de la jerarquía de fechas (solo
queda la ruta de navegación), porque cada uno lee toda la tabla.

**Búsqueda.** Cuando `search_fields` está configurado, aparece un cuadro de búsqueda y
coincide esos campos con `ILIKE` (PostgreSQL) / `LIKE` (MySQL, SQLite).
`search_help_text` se renderiza como su leyenda.

**Jerarquía de fechas.** Con `date_hierarchy` configurado, una miga de pan año → mes →
día se sitúa sobre la tabla; profundizar añade filtros de rango semiabierto en esa
columna usando extracción de fechas tri-dialecto (PostgreSQL `EXTRACT`, MySQL, SQLite
`strftime`).

---

## El formulario de cambio

`GET /<prefix>/<table>/new` (crear) y `GET /<prefix>/<table>/<pk>/edit` (editar)
renderizan el formulario. `fieldsets` agrupa las entradas en secciones con título; sin
él, todos los campos editables aparecen en un solo bloque.

Un formulario de creación que omite una columna obligatoria (not null, sin valor por
defecto) nunca podría guardar, así que la construcción del admin entra en pánico y nombra el
modelo y la columna. Una tabla `read_only` está exenta.

[![El formulario de cambio de Post agrupado en los conjuntos de campos Content y Publishing, cada campo con el widget de entrada adecuado para su tipo](../img/admin-fieldsets.png)](../img/admin-fieldsets.png)

Enviar un formulario valida la entrada, escribe la fila, registra una entrada de
auditoría y redirige a la vista de **detalle** de solo lectura
(`GET /<prefix>/<table>/<pk>`), que muestra cada campo más los inlines y la tarjeta de
auditoría (abajo). Los botones **Edit** y **Delete** de la página de detalle llevan al
formulario y a la confirmación de eliminación.

### Widgets de formulario

Cada campo renderiza por defecto una entrada que coincide con su tipo —
`<input type="number">` para enteros, `type="date"`/`datetime-local` para fechas,
`type="checkbox"` para booleanos, un `<textarea>` para cadenas largas, y así sucesivamente.
Una columna FK es una entrada simple (ver abajo). Un campo `choices` o `text_enum` es un
`<select>` de sus valores; cualquier otro valor enviado se rechaza con un error
de formulario. Sobrescribe por campo con
`formfield_overrides = "field:widget"`:

| Widget | Se aplica a | Renderiza |
|---|---|---|
| `textarea` | String | `<textarea>` multilínea |
| `password` | String | `<input type="password">` |
| `email` | String | `<input type="email">` |
| `url` | String | `<input type="url">` |
| `color` | String | `<input type="color">` |
| `slug` | String | entrada de texto con patrón de slug |
| `ipaddress` | String | entrada de texto con patrón de IP |
| `json` | Json | `<textarea>` monoespaciado |
| `hidden` | cualquiera | `<input type="hidden">` |

### Editar claves foráneas

Las columnas FK tienen tres modos de edición:

- **Por defecto** — una entrada simple para el id del objetivo.
- **`raw_id_fields`** — una entrada de id simple más un enlace de búsqueda; ideal cuando
  la tabla objetivo es demasiado grande para buscarla a mano.
- **`autocomplete_fields`** — una entrada con `<datalist>` que obtiene sugerencias consultando los `search_fields` del
  modelo objetivo mediante `GET /<prefix>/<target>/__autocomplete?q=…`.

Los campos muchos-a-muchos no se pueden editar en el admin. El formulario no tiene entrada
para una relación `m2m(...)`, así que guardar deja intactas sus filas de unión. Cámbialas en
código con el accesor de la relación, por ejemplo `product.tags_m2m().set(...)`.

### Campos precompletados y de solo lectura

`prepopulated_fields = "slug:title"` emite JS del lado del cliente que sluggifica el
campo fuente en el destino mientras escribes (combina varias fuentes con `+`, por
ejemplo `"slug:section+title"`). `readonly_fields` renderiza los campos nombrados como
texto escapado en el formulario en lugar de como entradas.

---

## Inlines

Los inlines muestran las filas de un modelo hijo directamente en la página del padre,
de modo que ambos se editan en un solo formulario. Registra uno a nivel de módulo:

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

En la página de **detalle** del padre los hijos se renderizan como una tabla de solo
lectura; en la página de **edición** se convierten en un FormSet editable (añadir /
cambiar / eliminar filas en el sitio). Opciones: `kind` (`Tabular` — una fila de tabla
por hijo, o `Stacked` — un conjunto de campos por hijo), `label`, `fields` (por defecto:
cada escalar excepto el FK), `extra` (filas en blanco ofrecidas para añadir), `max_num`
(un guardado que añade filas por encima se rechaza) y `readonly_fields`. Las filas inline
pasan por el hook `view` del hijo, los campos secretos nunca se muestran, y una fila extra
con una PK natural escrita se inserta.

[![La página de detalle de una entrada: campos de solo lectura, la tabla inline de Comments y la tarjeta de registro de auditoría que muestra la entrada de creación como un diff JSON](../img/admin-detail.png)](../img/admin-detail.png)

Para filas hijas adjuntadas mediante una clave foránea genérica (par content-type +
object-pk) en lugar de una única columna FK, usa
`register_admin_inline_generic!(parent, child, ct = "content_type_id", pk = "object_pk",
…)` — con las mismas opciones por lo demás.

---

## Acciones masivas

Nombra las acciones en `admin(actions = "...")`, luego registra un manejador por acción
en el `Builder`. El manejador recibe un `ActionCtx`: la transacción de escritura del
admin, las claves primarias de las filas seleccionadas que pasaron las comprobaciones
de permisos, el usuario para el que corrieron y (con tenancy) el inquilino:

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

Selecciona filas con las casillas, elige la acción en el selector y envía
(`POST /<prefix>/<table>/__action`). `delete_selected` está incorporada — no la
registras. Un nombre de acción listado en `admin(actions = ...)` sin un manejador
registrado simplemente no aparecerá.

`ActionPerm::Change` comprueba la acción como una edición: `{table}.change` más un hook de
objeto con el nombre de la acción. Una acción que borra debe pasar
`ActionPerm::Delete`, para que necesite
`{table}.delete` y ejecute en su lugar el hook `delete`. Sigue necesitando
`{table}.change`, y se audita y se señala como una edición.

El manejador escribe a través de `ctx.tx()`, de modo que sus escrituras y sus
filas de auditoría se confirman o se revierten juntas. Escribe solo a través de esa transacción: una segunda
conexión puede bloquear un pool SQLite de una sola conexión. `ctx.actor()` es quien lanzó
la acción; `ctx.method()`, `ctx.path()` y `ctx.client_ip()` describen la petición. La
petición en bruto (con cookies) está tras `ctx.raw_request_parts_with_credentials()`:
mantenla fuera de los logs.

---

## Registro de auditoría

Añade `audit(track = "field1, field2")` a un modelo y cada creación, actualización y
eliminación se registra en la tabla `rustango_audit_log` (creada por ti cuando ejecutas
`migrate`). `track` selecciona qué campos se capturan en el diff (omítelo para rastrear
todos los escalares). Las escrituras del admin, filas inline incluidas, se registran para
todo modelo: para un modelo `audit(...)` en la transacción de la escritura, así que una
entrada fallida deshace la escritura; para cualquier otro modelo con el mejor esfuerzo,
tras el commit.

```rust
#[rustango(table = "posts", audit(track = "title, body, status"))]
```

Cada entrada almacena la tabla, la clave primaria, la operación, la fuente, un diff por
campo (`{before, after}`) como JSON, el actor, una marca de tiempo y una huella
resistente a manipulaciones. Dos lugares lo exponen:

- La **página de detalle** del modelo gana una tarjeta **Audit trail** que lista los
  cambios recientes (quién, cuándo y el diff), con un enlace **View full history**
  (mostrado en la [captura de detalle](#inlines) de arriba).
- Las entradas de una fila se guardan bajo el texto canónico de su clave: `/posts/007`
  y `/posts/7` comparten un historial.
- La vista **Activity** de la barra lateral (`GET /<prefix>/__audit`) es un feed que
  cruza filas, del más reciente al más antiguo, con tarjetas de faceta para entidad /
  operación / fuente y un formulario de limpieza para purgar entradas de más de N días
  (lo cual se registra a su vez como una entrada de auditoría).
  Cada tarjeta de faceta muestra hasta 15 valores más el activo; "+N more"
  (`?facet_show_all=<col>`) lista como máximo 200, así que filtra el feed para ver el resto.
  Con `with_user_perms`, las tablas con un hook de queryset o `view` solo aparecen
  aquí para los superusuarios.

[![El feed de Activity: cada cambio auditado a través de los modelos con diffs JSON, tarjetas de faceta por tabla/operación/fuente y un formulario de limpieza](../img/admin-audit.png)](../img/admin-audit.png)

---

## Columnas calculadas y filtros personalizados

Cuando el bloque declarativo no es suficiente, dos macros a nivel de módulo extienden la
vista de lista:

**Columnas calculadas** — una columna derivada, no de base de datos:

```rust
rustango::register_admin_computed!(
    "posts", "word_count", "Words",
    |row| row.get("body").and_then(|v| v.as_str())
             .unwrap_or_default().split_whitespace().count().to_string(),
);
// then add `word_count` to admin(list_display = "...").
```

El closure recibe la fila como `serde_json::Value` y devuelve HTML preescapado. Una forma
de 5 argumentos añade `link = |row| Option<String>` para envolver la celda en un `<a>`.

**Filtros de lista personalizados** — lógica de filtrado que las autofacetas no pueden
expresar:

```rust
fn by_status(value: &str) -> Vec<rustango::core::Filter> { /* map value → predicates */ }

rustango::register_admin_list_filter!(
    "posts", "status", "Status",
    &[("draft", "Drafts"), ("published", "Published")],   // (value, label) choices
    by_status,                                            // fn(&str) -> Vec<Filter>
);
```

---

## Vistas, querysets y permisos personalizados

Tres macros de registro más se enganchan al comportamiento de un modelo registrado:

- **Páginas de admin personalizadas** —
  `register_admin_view!("posts", "duplicate", Method::POST, "Duplicate", handler)`
  monta una página/acción adicional en `/<prefix>/posts/duplicate`. El manejador es un
  `fn(Pool, Request) -> Response` asíncrono. (Los sufijos reservados como `new`,
  `__action`, `__autocomplete`, `{pk}`, `{pk}/edit`, `{pk}/delete` se omiten con una
  advertencia.) Con `with_user_perms`, un GET necesita `{table}.view` y un
  POST/PUT/PATCH/DELETE `{table}.change`; añade `perm = "publish"` para exigir `{table}.publish`.
  [Más abajo](#una-página-propia-dentro-del-marco-del-admin): mostrarla dentro del marco del admin.
- **Acotación de querysets** —
  `register_queryset_scope!("posts", hook)` donde `hook: fn(&Parts) -> Vec<Filter>`
  restringe lo que una petición puede ver (por ejemplo, solo las filas del usuario
  actual). Varios hooks sobre una tabla se componen. Una creación, edición o fila inline
  cuya FK apunta a una fila destino que sus hooks, el soft delete o el hook `view` ocultan
  se rechaza con "no such object".
- **Permisos a nivel de fila** —
  `register_object_permission!("posts", "change", check)` donde
  `check: fn(&Parts, Option<&Value>) -> bool` permite o deniega por fila. Los manejadores
  incorporados consultan las acciones `add`, `change`, `delete` y `view`; varios hooks se
  combinan con Y (AND). Una creación, edición o fila inline cuya fila guardada
  ocultaría el hook `view` es un 403 que no escribe nada. Las ediciones, borrados
  y acciones masivas juzgan la fila bloqueada en la transacción de escritura. Un
  hook `view` también oculta filas de la lista, del
  autocompletado, de los nombres de las facetas de FK y de los nombres de las celdas
  de FK. La lista lo ejecuta sobre cada fila que coinciden con sus filtros y su
  búsqueda, así que los totales, las facetas, los grupos de fechas y la búsqueda
  dejan fuera las filas ocultas; pasadas las 10 000 filas
  (`Builder::view_hook_scan_cap`) las retiene en su lugar. Un hook de queryset hace
  esto en SQL y escala.
- **Campos secretos** — un campo con el widget `password`
  (`formfield_overrides = "x: password"`) nunca muestra su valor y nunca se busca,
  filtra ni facetea. Nada más marca un secreto: da también ese widget a los campos
  `token` / `api_key`.

Para un control de acceso más grueso basado en codename, `Builder::with_user_perms([...])`
condiciona cada tabla a `{table}.view` / `.add` / `.change` / `.delete`: la ausencia de
`view` oculta el modelo y devuelve 403 con `{table}.view` a un usuario con sesión (404 sin sesión) en accesos directos, la ausencia de `change` lo
renderiza de solo lectura, y la ausencia de `add` / `delete` elimina esos botones.

### Una página propia dentro del marco del admin

Una vista personalizada puede responder con cualquier respuesta. Para que su
página se vea como el resto del admin (barra lateral, marca, mensajes), pide a la
petición su `AdminViewCtx` y deja que él muestre la página:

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

- **Quién entra** no cambia: el admin comprueba primero la sesión y el codename de
  la vista. Solo después la petición lleva un `AdminViewCtx`; en cualquier otro
  sitio `from_extensions` devuelve `None`.
- **`holds(table, codename)`** pregunta a la comprobación de permisos del propio
  admin. Un superusuario lo tiene todo, y una denegación personal gana al permiso
  de un rol. Es `false` para una tabla que este admin no muestra, y para `add`,
  `change` y `delete` en una tabla de solo lectura. Compruébalo otra vez en la
  vista que hace el trabajo: ocultar un botón no impide a nadie enviar la petición.
- **`AdminHtml`** tiene dos entradas. `text` escapa; úsalo para cada valor de un
  usuario o de la base de datos. `trusted` escribe el marcado tal cual; úsalo solo
  para marcado tuyo o de una plantilla que escapa sus valores.
- **`csrf_input()`** va en cada formulario que envía datos al admin. Un `<script>`
  o `<style>` en línea necesita `nonce="{csp_nonce()}"` con una política de
  seguridad de contenido estricta.
- `AdminPage` acepta además `with_subtitle`, `with_crumbs` (enlaces a páginas
  superiores, como `AdminCrumb::new(label, url)`) y `with_status`, por ejemplo 422
  para un formulario que se muestra otra vez con sus errores.
- **Solo tus páginas.** Con `#[rustango(access = "own_pages")]` en el modelo, el
  admin no tiene lista, formulario, borrado ni acción en lote para la tabla,
  tampoco para superusuarios. Tus vistas pueden usar entonces esas rutas: `""` es
  la página que enlaza la barra lateral, `"new"` el enlace para añadir, `"{id}"`
  una fila. Los nombres de permiso funcionan como antes.
- **`read_only(table)`** dice si el admin es de solo lectura ahí para todos.
  Pregúntalo antes de una escritura que exige un permiso propio, como `publish`.

---

## Autenticación

Por defecto el admin está **abierto** — cualquiera que pueda alcanzarlo puede usarlo.
Restríngelo de una de dos maneras:

- **Auth de sesión (incorporada).** `Builder::with_session_auth(secret)` monta
  `/login` + `/logout` (y una página opcional de cambio en `/account/password`) y
  envuelve cada otra ruta en middleware que redirige las peticiones anónimas al
  formulario de inicio de sesión. Las credenciales viven en la tabla
  `rustango_admin_users` (`username`, `password_hash` argon2, `is_superuser`, `active`,
  `created_at`); cambiar una contraseña revoca las demás sesiones de ese usuario. La
  autenticación de dos factores TOTP opcional está disponible tras la característica
  `totp`, con inscripción en `/account/totp`.

  ```rust
  let admin = admin::Builder::new(pool)
      .with_session_auth(session_secret)
      .secure_cookies(true)              // HTTPS-only cookie in production
      .build();
  ```

- **Ponle tu propia auth por delante.** Deja el admin abierto y coloca HTTP Basic auth,
  OAuth2 o SSO corporativo delante de la ruta de anidamiento con tu propio middleware.
  El admin solo monta CSRF con auth de sesión, y el navegador reenvía Basic auth por
  su cuenta, así que las mutaciones de un admin con Basic auth se pueden falsificar
  cross-site; consulta [Seguridad → CSRF](security.md#protección-contra-csrf).
  [Primeros pasos, Paso 14](getting-started.md#paso-14-registro-inicio-de-sesión-y-autenticación-jwt) muestra cómo
  se construye ese middleware, con tokens Bearer para una API.

Cuando la auth de sesión está activa, el pie de la barra lateral muestra una línea
**"Signed in as _username_"** y un botón **Logout** (un formulario `POST`). Los admins
independientes hacen POST a `{admin_prefix}/logout` por defecto; un admin de inquilino se
sitúa tras la propia ruta de logout de la capa de tenancy, así que apunta el botón allí
con `Builder::logout_url`:

```rust
let admin = admin::Builder::new(pool)
    .with_session_auth(session_secret)
    .logout_url("/staff-logout")       // POST target for the sidebar Logout button
    .build();
```

El builder del admin de inquilino conecta esto a su `RouteConfig::logout_url`
automáticamente, de modo que el botón siempre alcanza una ruta que existe.

El admin rechaza una edición que desmarca **active** en la fila del propio usuario
que ha iniciado sesión, igual que la consola de operador: pídeselo a otro admin.

Desmarcar **active** en el admin también fija `sessions_revoked_at`. Una escritura
directa del ORM en `active` no lo hace; en tu propio código usa
`rustango::auth::signed_cookie::deactivate::<AdminUser>(&pool, id)` (o `Operator`, `User`),
para que una reactivación posterior no reviva ninguna cookie antigua.

---

## Acceso de staff

Por defecto solo los superusuarios pueden entrar en un admin con
`with_session_auth`. Activa la feature `admin-staff` para dejar entrar a otros
usuarios admin, cada uno limitado a lo que le dan sus roles. Añade cuatro
tablas (`rustango_admin_roles`, `rustango_admin_role_permissions`,
`rustango_admin_user_roles`, `rustango_admin_user_permissions`) mediante la
app de sistema `rustango_admin_staff`; ejecuta `migrate` tras activarla. No
necesita tenancy.

Elige quién entra con `Builder::console_access(rule)`:

| Regla | Quién entra |
|---|---|
| `ConsoleAccess::SuperusersOnly` | Solo superusuarios (por defecto). |
| `ConsoleAccess::AccessAdmin` | Superusuarios y usuarios con `auth.access_admin`. |
| `ConsoleAccess::AnyActiveUser` | Todo usuario admin activo. `build()` lo rechaza en el nivel prod. |

Un usuario rechazado no recibe cookie: el formulario de login dice qué falta.
`console_access` y `with_user_perms` fijan ambos cómo el admin comprueba el
acceso; gana la última llamada.

Lo que ve un usuario de staff:

- Un modelo aparece si tiene `{table}.view`. Un acceso directo a un modelo
  oculto recibe un 403 que nombra el codename. Crear, cambiar y borrar
  necesitan `{table}.add` / `.change` / `.delete`; una escritura rechazada es
  un 403 que nombra `{table}.{action}`.
- Quien no tiene nada compartido ve "No models are shared with you yet".
- Una denegación (`granted = false` en un permiso de usuario) gana a todo rol.
- Los cambios valen desde la siguiente petición; no hace falta salir.
- Las tablas solo-admin (usuarios admin, configuración SSO, tablas de permisos
  de otras features) siguen siendo solo para superusuarios, den lo que den los
  roles. Lista las que el staff puede alcanzar con
  `Builder::staff_tables([...])`. Las tablas de permisos de staff se alcanzan
  por codename, así puedes delegar la gestión de roles.
- Un usuario de staff no puede dar más de lo que tiene, ni cambiar sus propios
  permisos, ni renombrar o borrar un rol gestionado. Se rechazan los codenames
  que el admin no conoce; los formularios de permisos ofrecen un selector con
  los conocidos.

La migración crea un rol gestionado `staff` con `auth.access_admin`. Gestiona
los roles desde la línea de comandos (ejecuta antes `migrate`: los comandos crean las tablas que faltan, pero solo la migración crea `staff`):

```bash
cargo run -- create-admin-role editors --perm auth.access_admin --perm post.view --perm post.change
cargo run -- create-admin alice --role editors
cargo run -- grant-admin-role bob editors
cargo run -- list-admin-roles --user bob
```

Los comandos están en [manage](manage.md). Los roles también se editan en el
propio admin.

En código, llama a `admin::Builder::new(pool).with_session_auth(secret).console_access(ConsoleAccess::AccessAdmin).staff_tables(["invoice"])` antes de `build()` (`ConsoleAccess` está en `rustango::admin::access`; `invoice` es un modelo de la app con `access = "admin_only"`).

**Errores.** Una tabla que el usuario no puede ver o escribir responde 403 con
`AdminError::MissingPermission { table, action }`. Una concesión que un usuario
staff no puede hacer se rechaza con `GrantRefusal` (`NotHeld`, `OwnGrants`,
`UnknownCodename`, `Managed`, …), mostrado en el formulario.
`ConsoleAccess::AnyActiveUser` con auth por sesión hace panic en `build()` en el tier prod.

**Tenancy.** `admin-staff` es para el admin simple y sus `rustango_admin_users`.
El admin de tenant usa los roles y concesiones propios de cada tenant
([Permisos](auth-backends.md#permisos-require_perm)); `console_access` allí toma
los mismos valores de `ConsoleAccess`.

**Backends.** Las cuatro tablas y las comprobaciones son iguales en PostgreSQL,
MySQL y SQLite. Los codenames se comparan exactamente, así que `Post.view` no es
`post.view`.

---

## Temas y marca

| Método | Efecto |
|---|---|
| `.theme_mode("light" \| "dark" \| "auto")` | Tema de color por defecto (establece `data-theme` en `<html>`). |
| `.title(s)` / `.subtitle(s)` | Texto de cabecera de la barra lateral. |
| `.brand_logo_url(url)` | Logo renderizado sobre el título. |
| `.brand_name(s)` / `.brand_tagline(s)` | Sobrescrituras por inquilino del título/subtítulo. |
| `.primary_color("#2c6fb0")` | Color de marca: botones, enlaces y el elemento activo del menú. El texto encima pasa a oscuro cuando el blanco se leería mal. |
| `.tenant_brand_css(css)` | Un bloque de variables CSS `:root{…}` prefabricado, incrustado inline para paletas por inquilino. |
| `.from_settings(pool, &settings)` | Construye la marca + visibilidad a partir de las secciones `[admin]` / `[brand]` de tu archivo de configuración; ver abajo. |

### Configuración: `[admin]` y `[brand]`

`Builder::from_settings(pool, &settings)` lee `[admin]` de
`config/default.toml` o `config/<env>_settings.toml`, y recurre a `[brand]`
para el aspecto. El `urls.rs` de un proyecto generado ya lo llama. Las
llamadas al `Builder` hechas después siguen prevaleciendo.

```toml
[admin]
title            = "Acme Admin"
subtitle         = "Back office"
logo_url         = "/static/acme-logo.png"
theme_mode       = "auto"           # auto | light | dark
url_prefix       = "/admin"
allowed_tables   = []               # empty = every registered model
read_only_tables = ["orders"]
```

| Clave | Por defecto | Recurre a | Qué hace |
|---|---|---|---|
| `title` | `Rustango Admin` | `[brand] name` | Cabecera de la barra lateral y el `<title>` de la página |
| `subtitle` | ninguno | `[brand] tagline` | Línea bajo la cabecera |
| `logo_url` | ninguno: sin logo | `[brand] logo_url` | Imagen junto a la cabecera |
| `theme_mode` | `auto` | `[brand] theme_mode` | Tema inicial, el `data-theme` de `<html>` |
| `url_prefix` | `/__admin` | `[routes] admin_url` | Prefijo de cada enlace del admin. Anida el router en la misma ruta: `Builder::settings_prefix(&settings)` la devuelve, y el scaffold recurre a `/admin` |
| `allowed_tables` | `[]`, todos los modelos | | Igual que `show_only` |
| `read_only_tables` | `[]` | | Igual que `read_only` |
| `require_access_admin` | `true` | | Solo admin de tenant: un no superusuario necesita `auth.access_admin`, si no 403. `false` deja entrar a todo usuario activo, limitado a sus permisos de tabla |

Una app multi-tenant (`Cli::tenancy()`) aplica también `title`, `subtitle`,
`url_prefix`, `allowed_tables` y `read_only_tables` al admin de tenant.

`[brand]` también da estilo a las páginas de error incorporadas, que activa `[errors]`; ver [Páginas de error](html-views.md#páginas-de-error).

`[brand] primary_color` tiñe este admin, la consola de operador y las páginas
de error. Con `Cli` y
`Builder::from_settings` la cookie de sesión es `Secure` salvo con
`[security] secure_cookies = false`. Un `Builder::new` suelto solo es `Secure` en
el nivel prod; llama ahí a `.secure_cookies(true)`.

El `config/dev_settings.toml` del scaffold define `[brand] tagline = "dev"`,
que aquí aparece como subtítulo; ver
[los lemas por nivel](operator-console.md#los-lemas-dev-y-staging).

**Tu propio logo.** `logo_url` va tal cual a `<img src>`. Sirve el archivo
desde tu app: ponlo en `assets/acme-logo.png`, añade
`.with_static("/static", "./assets")` a tu cadena `Cli::new()` en `main.rs`
y define `logo_url = "/static/acme-logo.png"`. El admin y el montaje estático
comparten host, así que una ruta funciona. Una URL completa a un CDN también.
`[brand] logo_path` es solo para la consola de operador; este admin lo ignora.

### Colores, fuentes y tema

Todas las páginas incorporadas comparten un tema: el admin, el login de tenant, la consola de operadores, las páginas de error, la página de bienvenida y las páginas de depuración. Son dos archivos en `styles/`:

- `tokens.css` guarda cada token de diseño como propiedad personalizada de CSS: colores (`--rg-bg`, `--rg-fg`, `--rg-primary`, …, claro y oscuro juntos con `light-dark()`), fuentes (`--rg-font-body`, `--rg-font-head`, `--rg-font-mono`), tamaños de texto (`--rg-fs-xs` … `--rg-fs-2xl`), espaciado (`--rg-s1` … `--rg-s7`), radios (`--rg-r1` … `--rg-r4`), sombras (`--rg-shadow-1` … `-3`) y apilado (`--rg-z-*`).
- `theme.css` guarda las reglas de los componentes y solo lee esos tokens.

Ninguna otra plantilla ni cadena de Rust contiene un bloque `<style>`, un atributo `style="…"` ni un color; un test falla si alguna lo hace.

**Tu propio tema.** Apunta `[theme] css` a una hoja de estilo, o llama a `Builder::theme_css(css)`, o a `rustango::theme::set_css(css)` en código. Se carga después del tema incorporado en cada página, así que cambiar un token restiliza todas:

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

El archivo se lee una vez al arrancar y se sirve como `theme-override.css?v=<hash>` junto a `theme.css`; las páginas que incrustan el tema (páginas de error, bienvenida) lo incrustan también. Un archivo que contiene `</style` se rechaza. `[brand] primary_color` sigue siendo el atajo de `--rg-brand`; los tonos de hover, suave y oscuro se derivan de él. Las sobrescrituras de bloques de plantilla siguen funcionando encima.

El tema sigue al sistema (`auto`) hasta que el usuario elige claro u oscuro con el botón de la barra superior; la elección se guarda en `localStorage`. Los tokens necesitan un navegador de 2024 o posterior (`light-dark()`, colores relativos).

`theme.css` se sirve bajo la URL estática (`/__static__` por defecto) con sus fuentes: Instrument Sans, Red Hat Text y Spline Sans Mono, subconjunto latino, alojadas por ti bajo la SIL Open Font License (`fonts/OFL.txt` está junto a ellas). Nada se carga desde un CDN. Cada pila de fuentes cae a las fuentes del sistema. Los enlaces llevan `?v=<hash>`, así que los archivos se cachean un año y un build nuevo obtiene URL nuevas. Si apuntas `static_url` a otro host, sirve también desde allí `theme.css`, `theme-override.css` y `fonts/`.

**CSP estricta.** Las hojas de estilo y las fuentes son del mismo origen, así que `default-src 'self'` las cubre. El color de marca es un `<style>` en línea y los scripts son etiquetas `<script>` en línea, cada uno con el nonce de la petición. Ninguna página usa un atributo `style="…"` ni un manejador de eventos en línea.

Tras crear, guardar, borrar o una acción en bloque, la página siguiente muestra una breve confirmación que se oculta sola a los cinco segundos. La redirección lleva un código fijo (`?_notice=saved`), nunca texto, así que un enlace manipulado solo puede mostrar uno de los mensajes de serie.

La página de inicio de sesión lista datos leídos de la configuración de este servidor: métodos de acceso, dos factores, las banderas de la cookie de sesión y el registro de auditoría. Nunca muestra la versión; la página de inicio la muestra tras iniciar sesión.

### El admin de inquilino

En un proyecto con tenancy, el admin de cada inquilino se sirve en el host de
ese inquilino, en `/admin` (`RouteConfig::admin_url`; el valor por defecto
`/__admin` del `Builder` solo no aplica). Los enlaces antiguos a `/__admin`
siguen llegando a él, salvo que `RouteConfig::legacy()` haga de `/__admin` la
ruta principal.

Un `TenantAdminBuilder` montado a mano debe elegir su autenticación antes de
`build()`: `.with_session(secret)` para el login del inquilino, o
`.without_auth("motivo")` para una demo o una intranet de confianza, donde
cualquier visitante puede leer y modificar el inquilino. Sin ninguno de los dos,
`build()` no compila; el motivo se registra al arrancar. `server::Builder` y
`Cli` añaden la sesión por ti.

Con sesión, un no superusuario entra solo con `auth.access_admin`
(directamente o mediante un rol); sin él recibe un 403. Desactívalo con
`.require_access_admin(false)` o `[admin] require_access_admin = false`.
En las tablas de roles, permisos de rol, roles de usuario y permisos de
usuario, un no superusuario concede o retira solo los codenames que tiene,
asigna solo roles cuyos codenames tiene todos y nunca cambia sus propios roles
o permisos. Borrar o renombrar un rol cuenta como retirar todos sus codenames.
Un rol marcado como gestionado (creado por `create_role`, `get_or_create_role` o
`create-role`) es el que los seeds y los mapas de roles SSO encuentran por su
nombre: solo un superusuario puede crear uno aquí, renombrarlo, borrarlo o
cambiar `managed`.
Cada cambio deja una fila de auditoría.

Mientras un operador suplanta, no hay ninguna fila de usuario conectada:
`AdminSession.user_id` es `None` (un `Option<i64>`), igual que
`TenantSessionPayload::user_id()`. Las páginas de cambio de contraseña y de TOTP
del admin rechazan a un operador que suplanta.

El admin de inquilino toma su nombre de `brand_name` de la fila `Org`, o si no
de `[admin] title`, o de `[brand] name`, o del nombre visible del tenant; la
barra lateral, el `<title>` y el encabezado lo muestran. El resto viene de la
fila `Org`: el logo es el subido en la página de edición de la consola, o si no el
logo del framework (`rustango.png` bajo la URL estática); el tema es
`theme_mode` y el color de acento `primary_color`, que también colorea los enlaces. Ver
[marca por tenant](operator-console.md#marca-por-tenant).

---

## Referencia del `Builder`

Cada método de `admin::Builder` (cada uno devuelve `Self` para encadenar salvo que se
indique lo contrario):

| Método | Propósito |
|---|---|
| `new(pool)` | Construir a partir de cualquier pool (PostgreSQL / MySQL / SQLite). Valores por defecto: prefijo `/__admin`, cookies de desarrollo. |
| `from_settings(pool, &settings)` | Construir a partir de configuración parseada (característica `config`). |
| `settings_prefix(&settings)` | Función asociada, no un paso del builder: el prefijo de montaje que piden los ajustes (`[admin] url_prefix`, si no `[routes] admin_url`), o `None`. |
| `title(s)` / `subtitle(s)` | Cabecera / subcabecera de la barra lateral. |
| `admin_prefix(p)` | Prefijo de URL — **debe coincidir con la ruta de anidamiento**. Por defecto `/__admin`. |
| `audit_url(u)` | Ruta de la vista de actividad/auditoría. Por defecto `/__audit`. |
| `static_url(u)` | Prefijo para los assets incrustados (favicon, logo). Por defecto `/__static__`. El admin simple sirve un prefijo de ruta bajo su montaje. |
| `change_password_url(u)` | Ruta de la página de autoservicio de cambio de contraseña (añade el enlace en la barra lateral). |
| `show_only([tables])` | Lista blanca de qué tablas aparecen; las demás devuelven 404 y quedan ocultas. |
| `read_only([tables])` | Renderiza esas tablas pero prohíbe crear/editar/eliminar. |
| `read_only_all()` | Marca **cada** tabla como de solo lectura. |
| `count_cap(n)` | Máximo de filas que cuentan la lista y el registro de auditoría (10 000 por defecto); por encima, "N+ rows". |
| `skip_count_for([tables])` | Omite `COUNT(*)` en tablas enormes (el paginador muestra "Page N"). |
| `view_hook_scan_cap(rows)` | Cuántas filas recorre la lista con los hooks `view` antes de retener el resto. Por defecto 10 000. |
| `with_user_perms([codenames])` | Condiciona tablas a `{table}.view/add/change/delete`. |
| `console_access(rule)` | (`admin-staff`) Quién puede entrar: `SuperusersOnly` (por defecto), `AccessAdmin`, `AnyActiveUser`. Ver [Acceso de staff](#acceso-de-staff). |
| `staff_tables([tables])` | (`admin-staff`) Tablas solo-admin que el staff puede alcanzar por codename. |
| `register_action(table, name, perm, handler)` | Registra un manejador de acción masiva; su `ActionCtx` lleva la transacción de escritura (las filas de auditoría se confirman con ella), las filas comprobadas y el usuario. |
| `with_session_auth(secret)` | Requiere inicio de sesión por cookie (`/login` + `/logout`). |
| `logout_url(u)` | Destino POST del botón Logout de la barra lateral. Por defecto `{admin_prefix}/logout`; los admins de inquilino lo ajustan a su ruta de logout de tenancy. |
| `secure_cookies(bool)` | Establece el flag `Secure` (solo HTTPS) en la cookie de sesión. `new` sigue a `[security].secure_cookies`, o si no es segura en el nivel prod. |
| `theme_mode(m)` | `"light"` / `"dark"` / `"auto"`. |
| `brand_logo_url(url)` | Logo sobre el título. |
| `brand_favicon_url(url)` | URL del favicon; sin valor se mantiene el icono incluido. |
| `brand_name(s)` / `brand_tagline(s)` | Sobrescrituras de marca por inquilino. |
| `primary_color(hex)` | Color de marca; fija el token `--rg-brand`. |
| `tenant_brand_css(css)` | Bloque de variables CSS por inquilino. |
| `impersonated_by(operator_id)` | Renderiza un banner de suplantación (consola de operador). |
| `tenant_mode()` | Oculta los modelos con ámbito de registro (se establece automáticamente para los admins de inquilino). |
| `registry_mode()` | Sirve un registro de tenancy: lista `Org`, `Operator` y las demás tablas del registro que un admin simple oculta. |
| `build()` | Finaliza y devuelve el `axum::Router`. |

---

## Referencia de rutas

Todas las rutas son relativas a `admin_prefix`:

| Ruta | Método | Qué |
|---|---|---|
| `/` | GET | Inicio — índice de modelos + acciones recientes. |
| `/<table>` | GET | Vista de lista (búsqueda, filtros, ordenación, paginación). |
| `/<table>` | POST | Envío de creación. |
| `/<table>/new` | GET | Formulario de creación. |
| `/<table>/<pk>` | GET | Vista de detalle (solo lectura), con inlines + tarjeta de auditoría. |
| `/<table>/<pk>` | POST | Envío de actualización. |
| `/<table>/<pk>/edit` | GET | Formulario de edición. |
| `/<table>/<pk>/delete` | POST | Eliminación (tras confirmación). Una fila a la que otras aún apuntan responde 409: una página para el navegador, JSON en otro caso. |
| `/<table>/__action` | POST | Ejecuta una acción masiva sobre los PK seleccionados. |
| `/<table>/__autocomplete` | GET | JSON de autocompletado de FK (`?q=`). |
| `/__docs` | GET | Referencia de modelos. |
| `/__audit` (o `audit_url`) | GET | Feed de actividad + limpieza. |
| `/login`, `/logout` | GET/POST | Auth de sesión (cuando está activada). |
| `/account/password`, `/account/totp` | GET/POST | Autoservicio de cambio de contraseña / inscripción TOTP. |
| `/account/totp/disable` | POST | Desactivar el TOTP con un código actual. |

Las rutas personalizadas registradas con `register_admin_view!` se montan en
`/<table>/<suffix>`.

---

## La referencia de modelos

Cada admin incluye una referencia de modelos en vivo en
`<prefix>/__docs` — un catálogo de solo lectura de cada modelo registrado con sus campos,
columnas, tipos, flags (PK, unique, …) y relaciones. Nada que configurar; se genera a
partir de tus modelos, así que nunca se desvía del esquema.

[![La referencia de modelos: los campos de cada modelo con nombre de columna, tipo Rust, flags y relaciones — generados a partir de los modelos](../img/admin-model-reference.png)](../img/admin-model-reference.png)

---

## Prueba el ejemplo

```bash
cd crates/rustango/examples/admin_demo
export DATABASE_URL=postgres://rustango:rustango@localhost:5432/admin_demo
cargo run -- migrate     # tables + the audit-log table
cargo run                # seeds demo data, serves the admin at /admin
```

En PowerShell:

```powershell
cd crates/rustango/examples/admin_demo
$env:DATABASE_URL = "postgres://rustango:rustango@localhost:5432/admin_demo"
cargo run -- migrate
cargo run
```

Luego abre <http://localhost:8080/admin> y entra en **Posts** para ver los filtros, la
búsqueda, la jerarquía de fechas, las acciones, los conjuntos de campos, los comentarios
inline, el registro de auditoría y la referencia de modelos — cada captura de esta
página — en un solo lugar.


---

## Véase también

- [El recetario del ORM](orm.md) — los modelos a partir de los cuales se genera el admin (incl. el registro de auditoría compartido).
- [Vistas HTML](html-views.md) — las vistas genéricas basadas en clases sobre las que se construye el admin.
- [Backends de autenticación](auth-backends.md) · [Sesiones](auth-sessions.md) — asegurar el admin tras un inicio de sesión.
- [Guía de seguridad](security.md) — endurecimiento antes de exponerlo.
