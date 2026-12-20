# Serializadores

Un serializador convierte una instancia de modelo en una forma tipada, lista para
JSON — y de vuelta a la entrada. Es la capa entre tus modelos y la superficie
JSON de tu API: declara
una struct, anota sus campos y obtienes una salida controlada (renombrar, ocultar,
calcular, anidar), validación a nivel de campo y de objeto, y un enganche limpio
con los ViewSets.

Una cosa que conviene interiorizar de entrada: un
serializador de Rustango **da forma a los datos, no los persiste**. No hay ningún
`serializer.save()` que escriba en la base de datos — de eso se encarga el ORM. El
serializador mapea un modelo a JSON (`from_model` → `to_value`), declara qué campos
son escribibles y valida. Lo compones con el ORM y los ViewSets en lugar de enrutar
escrituras *a través* de él.

> **¿Algún término nuevo aquí?** — *serializer*, *model*, *ORM*? El
> [glosario](glossary.md) define cada uno en lenguaje llano.

[![Un serializador de Rustango: read_only, renombrado con source, un campo de método calculado, una FK anidada y un campo write_only — declarados en una sola struct](../img/serializers.png)](../img/serializers.png)

> **Fuente:** `rustango::api::serializer` (`ModelSerializer`, `#[derive(Serializer)]`,
> los atributos de campo `#[serializer(...)]`) — tras la característica `serializer`
> (activada por defecto).
>
> **Versiones ejecutables:** el serializador mínimo se incluye en el ejemplo probado
> [`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/src/post_serializer.rs),
> y el comportamiento completo del derive está cubierto por las propias pruebas
> unitarias del framework — `crates/rustango/tests/serializer_derive.rs` y
> `serializer_cross_validate.rs`. Si algún fragmento parece desalineado, compáralo
> con ellas.

---

## Tabla de contenidos
- [Inicio rápido](#inicio-rápido) · [El trait `ModelSerializer`](#el-trait-modelserializer)
- [Atributos de campo](#atributos-de-campo) — la referencia completa
- [Campos calculados](#campos-calculados) · [Serializadores anidados](#serializadores-anidados) · [Colecciones](#colecciones-many) · [Campos slug](#campos-slug-relacionados)
- [Validación](#validación) · [Campos enum](#campos-enum) · [Validación unique-together](#validación-unique-together)
- [Salida con hipervínculos](#salida-con-hipervínculos) · [Serializar listas](#serializar-listas)
- [Usar un serializador con un ViewSet](#usar-un-serializador-con-un-viewset) · [Validar en un handler personalizado](#validar-en-un-handler-personalizado)
- [OpenAPI](#esquemas-openapi) · [Scaffolding](#scaffolding) · [Renombrar claves](#renombrar-y-ocultar-claves-con-serde) · [Ajustes y límites](#ajustes-y-límites-actuales)

---

## Inicio rápido

Un serializador es una struct simple con `#[derive(Serializer)]` y un
`#[serializer(model = …)]` que apunta al modelo del que mapea. Necesita dos derives
acompañantes: `serde::Deserialize` (para que también pueda parsear el JSON entrante)
y `Default` (para que los campos excluidos/opcionales puedan inicializarse).

```rust
use rustango::Serializer;
use rustango::api::serializer::ModelSerializer;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    pub title: String,

    #[serializer(source = "body")]      // JSON key `content`, read from model.body
    pub content: String,

    #[serializer(read_only)]            // in output, never accepted on write
    pub published_at: Auto<DateTime<Utc>>,
}
```

Úsalo:

```rust
let post = Post::objects().find(42, &pool).await?.expect("post 42");

let one  = PostSerializer::from_model(&post).to_value();   // a JSON object
let many = PostSerializer::many_to_value(&posts);          // a JSON array
```

`from_model` clona los campos del modelo dentro de la struct (respetando los
atributos de más abajo); `to_value` la serializa (omitiendo los campos
`write_only`). Ese es todo el bucle central.

---

## El trait `ModelSerializer`

`#[derive(Serializer)]` implementa `ModelSerializer` (más un `serde::Serialize`
que respeta `write_only`, y una impl de `OpenApiSchema` bajo la característica
`openapi`). La superficie del trait:

| Método | Firma | Notas |
|---|---|---|
| `from_model` | `fn(model: &Self::Model) -> Self` | Mapea un modelo → serializador. Generado; no sobrescribible. |
| `to_value` | `fn(&self) -> serde_json::Value` | Serializa a JSON (omite `write_only`). Sobrescribible. |
| `many` | `fn(&[Self::Model]) -> Vec<Self>` | `from_model` por lotes. Sobrescribible. |
| `many_to_value` | `fn(&[Self::Model]) -> serde_json::Value` | Lote → array JSON. Sobrescribible. |
| `readable_source_fields` | `fn() -> &'static [&'static str]` | Las **columnas del modelo** que la salida copia directamente del modelo (resueltas por `source`; sin `write_only`, `skip`, campos calculados ni relaciones). `?ordering=` de un ViewSet recurre a estas. Generado. |
| `writable_fields` | `fn() -> &'static [&'static str]` | Nombres de campo del serializador aceptados en escritura (excluye `read_only`, `skip`, `method`, `nested`, `many`, `slug`). |
| `writable_source_fields` | `fn() -> &'static [&'static str]` | Las **columnas del modelo** de los campos escribibles (resueltas por `source`). La ruta de escritura del ViewSet persiste solo estas. Generado. |
| `from_writable_json` | `fn(&Value) -> Result<Self, FormErrors>` | Construye una instancia a partir del cuerpo de una petición usando solo los campos escribibles (el resto toma su valor por defecto); los errores de parseo por campo → `FormErrors`. Generado. |
| `validate_patch` | `fn(&Self::Model, &Value) -> Result<(), FormErrors>` | Valida una actualización parcial: las reglas de campo solo corren sobre las claves que envía el cuerpo; el enganche entre campos ve la fila guardada con esas claves encima. Generado. |
| `validate` | `fn(&self) -> Result<(), FormErrors>` | Ejecuta las restricciones declarativas, luego los validadores por campo, luego el de entre campos. No hace nada cuando no hay nada que comprobar. Generado cuando lo hay. |

"Sobrescribible" vale para un `impl ModelSerializer` escrito a mano. El derive
escribe su propio bloque impl, así que en un serializador derivado estos métodos
son fijos; un método inherente con el mismo nombre solo cambia las llamadas
directas, no lo que ejecuta un ViewSet.

Deliberadamente **no** hay `create` / `update` / `save` en el trait — las
escrituras pasan por el ORM (`model.save(&pool)`). Cuando un serializador se conecta
a un [ViewSet](viewsets.md), la ruta de create/update usa `from_writable_json()` +
`validate()` + `writable_source_fields()` para validar y filtrar la petición antes
de guardar.

---

## Atributos de campo

Todo se controla con `#[serializer(...)]` en cada campo. El conjunto completo:

| Atributo | `from_model` hace | ¿En la salida JSON? | ¿Escribible? |
|---|---|---|---|
| *(ninguno)* | mapea desde el modelo | sí | sí |
| `read_only` | mapea desde el modelo | sí | **no** |
| `write_only` | `Default::default()` | **no** | sí |
| `source = "x"` | mapea desde `model.x` (renombra) | sí | sí |
| `skip` | `Default::default()` — lo asignas tú mismo | sí | no |
| `method = "fn"` | llama a `Self::fn(&model)` | sí | no |
| `nested` | recorre una FK → `Child::from_model(parent)` | sí | no |
| `nested(strict)` | igual, pero `from_model` entra en pánico si la FK no fue cargada (un ViewSet renderiza `null` en su lugar) | sí | no |
| `requires_perm = "codename"` | salida y entrada solo para un llamante que tenga el codename; ver [ViewSets](viewsets.md) | según el llamante | según el llamante |
| `method = "fn", context` | el método recibe también al llamante: `fn(&Model, &SerializerContext)` | sí | no |
| `many = ChildSer` | inicializa `Vec::new()`; rellena vía `set_<field>(&[Child])` | sí | no |
| `slug = "name"` | clona `model.<source>.value()?.name` | sí | no |
| `validate = "fn"` | validador por campo ejecutado por `validate(&self)` | n/a | n/a |
| `validate_in = "fn"` en la struct | comprobación async de todo el cuerpo en la transacción de la escritura; ver [Validación](#validación) | n/a | n/a |

**Mutuamente excluyentes** (errores de compilación si se combinan): `read_only` +
`write_only`; `method` + `source`; `slug` + cualquiera de `method` / `nested` /
`many`.

**Validadores declarativos.** `max_length = N`, `min_length = N`, `min = N` y
`max = N` añaden validación en tiempo de escritura a un campo sin cambiar su forma de
salida (y un campo sin ninguno de ellos hereda los límites del modelo). Consulta
[Validación](#validación).

`write_only` es para datos solo de entrada (una contraseña, un token de un solo uso):
presente en `writable_fields()`, ausente de la salida. `skip` es la escotilla de
escape opuesta — el campo no se lee del modelo y no es escribible, así que lo pueblas
a mano tras `from_model` (p. ej. una lista de ids de etiquetas que obtienes por
separado).

> **`write_only` no transforma el valor.** Un campo `write_only` se acepta en
> escritura y se persiste **tal cual** — el serializador nunca lo hashea ni lo cifra.
> Para una contraseña, hashéala tú mismo (consulta [Contraseñas](auth-passwords.md))
> antes de `save()`; los campos `read_only`, en cambio, se ignoran silenciosamente en
> escritura en lugar de rechazarse.

---

## Campos calculados

Con `method = "fn"` el campo se calcula en lugar de leerse de una columna. Declara el campo, luego escribe
una función asociada `fn(&Model) -> FieldType`; se llama durante `from_model`:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub title: String,
    #[serializer(method = "excerpt")]
    pub excerpt: String,
}

impl PostSerializer {
    fn excerpt(model: &Post) -> String {
        model.body.chars().take(80).collect::<String>() + "…"
    }
}
```

Los campos calculados son solo de salida (excluidos de `writable_fields()`).

---

## Campos enum

Un enum es una lista fija de opciones, como las tallas S, M y L. Un campo de modelo
guardado como [`TextEnum`](models.md) va tal cual en un serializador:

```rust
#[derive(rustango::TextEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
pub enum Status { #[default] Draft, OnAir }

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostOut {
    pub title: String,
    pub status: Status, // "draft" / "on_air"
}
```

```text
POST /api/posts {"title": "Hi", "status": "burnt"}
422 { "error": "validation_failed", "details": { "status": ["…"] }, … }
```

El JSON lleva el nombre guardado. Un nombre que no está en la lista da un `422` que
nombra el campo, y el documento [OpenAPI](openapi.md) lista los nombres permitidos.
Para describir el enum tú mismo, implementa `OpenApiSchema`; entonces se usa el tuyo.

---

## Serializadores anidados

`nested` incrusta otro serializador recorriendo una clave foránea cargada. El tipo
del campo es el serializador hijo:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Comment)]
pub struct CommentSerializer {
    pub id: Auto<i64>,
    pub body: String,
    #[serializer(nested)]               // reads the loaded `author` FK
    pub author: AuthorBrief,
}
```

La FK ya debe estar cargada (vía `select_related` / una obtención eager). Una
`Option<ForeignKey<T>>` nullable va a un campo `Option<Child>`, y un NULL se
muestra como `null`. Si **no**
fue cargada, el campo recurre a `Default::default()` en lugar de entrar en pánico —
en producción se degrada con elegancia ante un prefetch faltante. En pruebas, usa
`#[serializer(nested(strict))]` para convertir ese fallback en un pánico, de modo que
un prefetch olvidado se detecte. Apunta a una FK con otro nombre con `source`:

```rust
#[serializer(nested, source = "owner")]
pub author: AuthorBrief,
```

Los campos anidados son **de solo lectura** en la forma de salida — los objetos
anidados escribibles todavía no están soportados (consulta
[límites](#ajustes-y-límites-actuales)).

---

## Colecciones (`many`)

Para hijos uno-a-muchos o M2M, `many = ChildSerializer` declara un campo `Vec<…>`.
Como el accesor M2M/relacionado es async, la macro no puede cargarlo automáticamente;
inicializa el vec vacío y emite un helper `set_<field>(&[ChildModel])` que llamas tras
obtener los hijos:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostWithTags {
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(many = TagBrief)]
    pub tags: Vec<TagBrief>,
}

// usage
let tag_ids: Vec<i64> = post.tags_m2m().all(&pool).await?;   // ids, not rows
let tags = Tag::find_many(tag_ids, &pool).await?;
let mut s = PostWithTags::from_model(&post);
s.set_tags(&tags);                       // generated setter, named set_<field>
let json = s.to_value();
```

---

## Campos slug relacionados

`slug = "name"` expone una relación mediante un campo legible: en lugar de un id de FK o un objeto
anidado completo, emite un único campo con nombre extraído del padre cargado.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(slug = "name", source = "author")]   // author.name as a flat field
    pub author_name: String,
}
```

Como nested, lee de una FK cargada y recurre al valor por defecto cuando no está
cargada; una `Option<ForeignKey<T>>` NULL se muestra como `null` en un campo
`Option`. Es solo para visualización (no escribible).

---

## Validación

Tres capas, todas aflorando como `rustango::forms::FormErrors` (y, en una escritura
de ViewSet, un `422` con los mensajes por campo en `details`). Se ejecutan en este orden: restricciones
declarativas, luego validadores por campo, luego el enganche entre campos.

**Restricciones declarativas (heredadas automáticamente del modelo).**
`max_length`, `min_length`, `min` y `max` son atributos de campo — y cuando los
omites un campo **hereda del modelo** su `max_length` / `min` / `max` / `choices`.
Así que una columna `#[rustango(max_length = 200)]` recibe la comprobación de
longitud sin ningún atributo de serializador en absoluto. Se comprueban en cada campo escribible, convirtiendo los
`500` de restricción de base de datos que habría en `422` amables:

```rust
#[serializer(model = Widget)]
struct WidgetSerializer {
    pub code: String,               // inherits the model's max_length
    #[serializer(max_length = 4)]   // overrides the model's bound
    pub note: String,
    pub priority: i64,              // inherits the model's min / max
    pub status: String,             // inherits the model's choices
}
```

Los mensajes son: `"Ensure this value has at most N characters."`,
`"Ensure this value has at least N characters."`, `"Ensure this value is ≥ N."` /
`"≤ N"`, y `"Select a valid choice."` para un valor no vacío fuera de `choices`. Una cadena
vacía en un campo con choices que no es `blank` falla en cambio en la comprobación del
modelo: ``"`` is not one of: draft, published"``. (`min_length` es solo de serializador;
`choices` se hereda del modelo — no existe un atributo `choices`.)

**Por campo** (personalizado) — declara `validate = "fn"` y escribe
`fn(value: &FieldType) -> Result<(), String>`:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    #[serializer(validate = "title_min_3")]
    pub title: String,
    pub body: String,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 { Err("title must be at least 3 chars".into()) } else { Ok(()) }
    }
}
```

El derive genera un `validate(&self)` que ejecuta cada validador por campo y recoge
los fallos en un `FormErrors` indexado por nombre de campo.

**Entre campos** — añade `#[serializer(validate = "cross_validate")]` en la
struct y escribe `fn cross_validate(&self) -> Result<(), FormErrors>`. Corre al
final, y sus errores se fusionan con los de los campos. Usa este enganche, no un
`fn validate(&self)` inherente escrito a mano: un ViewSet llama al `validate` del
trait y nunca ve uno inherente.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post, validate = "cross_validate")]
pub struct PostSerializer {
    pub title: String,
    pub body: String,
}

impl PostSerializer {
    fn cross_validate(&self) -> Result<(), rustango::forms::FormErrors> {
        let mut errors = rustango::forms::FormErrors::default();
        if self.title.is_empty() {
            errors.add("title", "title cannot be empty");          // field error
        }
        if self.body.starts_with(&self.title) {
            errors.add_non_field("body must not repeat the title"); // object-level error
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}
```

`FormErrors` separa los errores de **campo** (`add(field, msg)`, un
`HashMap<String, Vec<String>>`) de los errores **no de campo**
(`add_non_field(msg)`). Inspecciónalos con `.fields()`, `.non_field()`,
`.get(field)`, `.is_empty()`, y combínalos con `.merge(other)`. Más allá de las
restricciones declarativas de arriba (`max_length` / `min_length` / `min` / `max` /
`choices` heredados), las reglas personalizadas son funciones simples — no hay magia
de `email`/regex, lo que mantiene la validación personalizada explícita y verificable.
Fuera de un ViewSet, el framework no renderiza el mapa de campos por ti. `?` hacia
un `RustangoError` responde `422`, pero con los errores como un solo mensaje de
texto. Para la forma `{field: [msgs]}` de un ViewSet, construye el cuerpo `422` tú
mismo a partir de `.fields()` y `.non_field()`.

En una actualización parcial (`PATCH`), un ViewSet llama a `validate_patch` en su
lugar: las reglas de campo solo corren sobre las claves que envía el cuerpo, y el
enganche entre campos ve la fila guardada con esas claves encima.

**Una comprobación que pregunta a la base de datos** — `validate` no puede ejecutar una
consulta. `validate_in` sí: es una `async fn` que se ejecuta en la transacción de la
escritura, después de pasar las comprobaciones simples.

```rust
use rustango::api::serializer::ValidateCtx;
use rustango::http::api_errors::ApiError;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post, validate_in = "title_is_free")]
pub struct PostIn { pub title: String }

impl PostIn {
    async fn title_is_free(&self, ctx: &mut ValidateCtx<'_>) -> Result<(), ApiError> {
        let mut same = Post::objects().where_(Post::title.eq(self.title.clone()));
        if let Some(SqlValue::I64(id)) = ctx.key() {
            same = same.where_(Post::id.ne(*id)); // la propia fila no cuenta
        }
        let found = same.count_on(ctx.tx()).await;
        match found.map_err(|e| ApiError::internal(e.to_string()))? {
            0 => Ok(()),
            _ => Err(ApiError::validation("invalid input")
                .with_details(serde_json::json!({ "title": ["is already taken"] }))),
        }
    }
}
```

```text
POST /api/posts {"title": "Hello"}
422 { "error": "validation_failed", "details": { "title": ["is already taken"] }, … }
```

- Se ejecuta al crear, al crear en masa, en PUT y en PATCH de un ViewSet. En un PATCH, `self`
  es la fila guardada con los cambios enviados.
- `ctx.tx()` es la transacción, `ctx.key()` la clave de la fila cambiada (`None` al crear), y
  `ctx.parts()`, `ctx.user_id()` y `ctx.is_superuser()` dicen quién pregunta.
- Mantén también la restricción de unicidad en la base de datos: dos peticiones pueden
  comprobar a la vez, y solo la base de datos ve las dos.

---

## Validación unique-together

Para comprobar antes de guardar que una fila candidata no colisionará en un
índice único multicolumna, llama a
`check_unique_together` antes de guardar (recibe al final un `&Pool`, o un
`&mut PoolTx` abierto para comprobar dentro de la transacción; funciona en todos los backends):

```rust
use std::collections::HashMap;
use rustango::core::SqlValue;
use rustango::api::serializer::check_unique_together;

let mut values: HashMap<&'static str, SqlValue> = HashMap::new();
values.insert("org_id",  SqlValue::I64(self.org_id));
values.insert("user_id", SqlValue::I64(self.user_id));

// None on insert; Some(&pk) on update so the row doesn't clash with itself.
check_unique_together(Membership::SCHEMA, &values, None, &pool).await?;
```

Recorre los índices únicos multicolumna declarados del modelo y devuelve
`Err(FormErrors)` con un error no de campo por colisión
(`"The fields a, b must be unique together."`). El `unique` de una sola columna se
deja al manejo de conflictos del insert; los índices parciales (`unique_when`) se
omiten. Una restricción con una columna ausente de `values`, o puesta a
`SqlValue::Null`, también se omite, porque un NULL nunca colisiona. Una consulta
fallida devuelve `Err` en lugar de "sin colisión".

---

## Salida con hipervínculos

Para una forma con hipervínculos (URLs de recursos en lugar de
ids desnudos), dos helpers post-procesan el JSON:

```rust
use rustango::api::serializer::{hyperlink_url, hyperlinked_to_value};
use std::collections::HashMap;

let base = PostSerializer::from_model(&post).to_value();

let mut fk_templates = HashMap::new();
fk_templates.insert("author_id", "/api/users/{pk}");

let out = hyperlinked_to_value(base, "/api/posts/{pk}", "id", &fk_templates);
// → { "url": "/api/posts/42", "author_id_url": "/api/users/7", "id": 42, ... }
```

`hyperlink_url(template, &pk)` sustituye cada `{pk}`, codificado como un segmento de ruta;
`hyperlinked_to_value` añade una `url` de nivel superior más un `<fk>_url` por
plantilla (FK null → URL null). Las claves originales id/`<fk>_id` se conservan
(elimínalas después si quieres que desaparezcan).

---

## Serializar listas

`many_to_value(&models)` devuelve un array JSON de objetos serializados. Los ViewSets
envuelven una página de ellos en el envoltorio estándar:

```json
{ "count": 100, "page": 1, "page_size": 20, "last_page": 5, "results": [ { … }, { … } ] }
```

(Ese es el envoltorio de número de página por defecto; consulta
[Paginación](viewsets.md#paginación) para las formas de cursor y limit/offset.)

---

## Usar un serializador con un ViewSet

Conecta un serializador a un [ViewSet](viewsets.md) y dirige todo el recurso REST —
**salida y entrada**, en cada backend (PostgreSQL, MySQL, SQLite):

```rust
#[derive(ViewSet)]
#[viewset(model = Post, fields = "id, title, body", serializer = crate::PostSerializer, ordering = "-published_at")]
pub struct PostViewSet;
// or, on the builder: ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).serializer::<PostSerializer>()…
```

- **Salida** — las respuestas de `list` / `retrieve` / `create` / `update` se
  renderizan a través de `from_model`, así que `source` / `method` / `read_only` /
  `write_only` dan forma al JSON.
- **Entrada** — `create` / `update` ejecutan el `validate()` del serializador (un
  fallo es un `422` con `details` = `{field: [msgs]}`), y solo se escriben los
  campos escribibles — los campos `read_only` / calculados que un cliente envíe se
  ignoran, resueltos por `source` a la columna del modelo.

El ViewSet dirige esto a través de tres métodos de `ModelSerializer` que el derive
genera: `validate()`, `writable_source_fields()` y `from_writable_json()`. Consulta la
[guía de ViewSets](viewsets.md#el-matrimonio-con-el-serializador-entrada--salida) para el
comportamiento completo y un ejemplo trabajado.

También puedes usar un serializador **de forma independiente** — mapea una fila y
emite su JSON desde cualquier handler:

```rust
let post = Post::objects().find(42, &pool).await?.expect("post 42");
let body = PostSerializer::from_model(&post).to_value();   // shaped JSON
```

---

## Validar en un handler personalizado

Fuera de un ViewSet, el serializador deriva `serde::Deserialize`, así que puedes
parsear el cuerpo de una petición dentro de él, ejecutar `.validate()` y — en caso de
éxito — mapear los datos sobre un modelo y `save(&pool)`. `from_writable_json()`
construye una instancia solo a partir de las claves escribibles (los campos de solo
lectura / calculados toman su valor por defecto), y `writable_fields()` /
`writable_source_fields()` te dicen qué claves se aceptan — la misma maquinaria que el
ViewSet usa internamente.

---

## Esquemas OpenAPI

Con la característica `openapi` activada, el derive también emite una impl de
`OpenApiSchema`: los tipos de campo se mapean a tipos de JSON-schema, `Option<T>` pasa
a ser nullable-y-no-requerido, y los campos `write_only` se excluyen del esquema de
respuesta. Esto es lo que alimenta la documentación de API generada — sin ningún
esquema separado que mantener.

> **Análisis en profundidad:** [OpenAPI](openapi.md) — convierte este esquema (más las
> rutas CRUD de tu ViewSet) en una especificación OpenAPI 3.1 completa servida con
> Swagger UI / Redoc.

---

## Scaffolding

Genera un esqueleto de serializador con la CLI de manage:

```bash
cargo run -- make:serializer PostSerializer --model Post
```

Escribe un módulo inicial que rellenas:

```rust
//! Auto-scaffolded by `manage make:serializer PostSerializer`.

use rustango::sql::Auto;
use rustango::Serializer;

use crate::models::Post;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    // A serializer field must match its model field's type exactly.
    // ...
    #[serializer(read_only)]
    pub id: Auto<i64>,
    // pub title: String,
    // #[serializer(source = "body")]   // publish under a different name
    // pub content: String,
}
```

El archivo va a `src/post_serializer.rs`; `--model` vale `Post` por defecto, y
un archivo existente nunca se sobrescribe. Luego registra el módulo: `pub mod
post_serializer;` en `src/lib.rs` (o `mod post_serializer;` en `src/main.rs`
cuando el proyecto no tiene `lib.rs`). El comando imprime la línea a añadir.

---

## Permisos, contexto y prefetch

Dos cosas necesitan la feature `tenancy`. `#[serializer(requires_perm = "codename")]` deja el campo fuera de la salida salvo que el usuario conectado tenga el codename, y una escritura que lo envía es un `403`. `#[serializer(method = "fn", context)]` recibe un `SerializerContext` con el usuario y sus codenames. Ambos leen el usuario que un ViewSet toma de la petición; sin `tenancy` no existe, así que un campo `requires_perm` siempre está oculto y una escritura que lo envía siempre es `403`, incluso para un superusuario. `context` tampoco ve usuario. Úsalos con un ViewSet en `tenant_router` (consulta [ViewSets](viewsets.md)).

Un campo `nested` o `many` lee relaciones que la consulta ya cargó: añade `select_related` / `prefetch_related` en el ViewSet (consulta [ViewSets](viewsets.md)); una relación no cargada se muestra como `null` o lista vacía.

El contexto también lee la petición: `ctx.header("accept-language")`, `ctx.query("expand")` y `ctx.extension::<T>()` (consulta [ViewSets](viewsets.md#renderizar-para-quien-llama)).

---

## Renombrar y ocultar claves con `#[serde(...)]`

La clave JSON es el nombre del campo. Para escribir otra, por ejemplo `type`, que
es una palabra reservada en Rust, pon `#[serde(rename = "…")]` en el campo:

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Ticket)]
pub struct TicketSerializer {
    #[serde(rename = "type")] // el JSON dice "type", la columna del modelo sigue siendo `kind`
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")] // sin clave "note" cuando está vacío
    pub note: Option<String>,
}
```

`{ "type": "bug" }` es entonces la salida, y también lo que un ViewSet lee del
cliente. El derive entiende `rename`, `skip`, `skip_serializing`,
`skip_deserializing` y `skip_serializing_if` en un campo, y `rename_all =
"camelCase"` en el struct. Funcionan igual en `to_value()`, en un ViewSet y en tu
propio `Json(out)`. `source` va en la otra dirección: el campo tiene su propio
nombre y `source` dice qué columna del modelo lo llena.

---

## Ajustes y límites actuales

Unos cuantos filos afilados y escotillas de escape que conviene conocer:

- **Campos condicionales.** No hay selección de campos en tiempo de ejecución (los
  campos están fijados en tiempo de compilación). Un campo `Option<T>` vacío se
  muestra como `null`; con `#[serde(skip_serializing_if = "Option::is_none")]`
  desaparece.
- **Forma de salida personalizada.** Para un objeto JSON totalmente a medida,
  post-procesa el resultado de `to_value()`, o escribe `impl ModelSerializer` a
  mano (con tu propio `serde::Serialize`) en lugar de derivarlo.
- **Los objetos anidados escribibles** no están soportados — los campos `nested` /
  `many` / `slug` son solo de salida. Acepta las escrituras como ids escalares y
  resuélvelas tú mismo.
- **Los validadores integrados son solo de longitud/rango/opción** — `max_length` /
  `min_length` / `min` / `max` (y `choices` heredados) son declarativos; otras reglas
  (`email`, regex, …) son funciones que escribes tú (consulta
  [Validación](#validación)).
- **Un validador por campo por cada campo.** Para varias reglas en un campo,
  combínalas en la función de ese campo, o añade un enganche `validate = "fn"` en la struct.
- **El serializador no persiste.** Mapea → valida → entrega los datos al ORM; no hay
  `serializer.save()`.

---

## Pruébalo

El serializador mínimo se incluye en el ejemplo
[`getting_started_blog`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/getting_started_blog/src/post_serializer.rs)
(Paso 13 de la guía de primeros pasos). El comportamiento completo del derive — los
atributos de campo, los campos calculados/anidados/many, y ambas capas de validación —
está cubierto por las propias pruebas unitarias del framework (sin necesidad de base
de datos):

```bash
cd crates/rustango
cargo test --test serializer_derive          # field attrs, method, nested, many, slug, OpenAPI
cargo test --test serializer_cross_validate  # per-field + cross-field validation aggregation
```

---

## Véase también

- [ViewSets](viewsets.md) — conecta un serializador a una API CRUD JSON.
- [Vistas HTML](html-views.md) — la alternativa renderizada en el servidor a una API JSON.
- [OpenAPI](openapi.md) — los campos de un serializador se convierten en un esquema de componente.
- [Recetario del ORM](orm.md) — los modelos desde los que mapean los serializadores.
