# Modelos

Un modelo es una struct de Rust que se asigna a una tabla de base de datos. Añade
`#[derive(Model)]`, anota los campos, y **Rustango** genera el esquema, un punto de
entrada de consultas con tipos seguros y los métodos `save`/`find`/`delete` — un modelo
de tipo Active Record, con el compilador verificando tus columnas. Esta es
la referencia de **declaración**: cada tipo de campo, cada opción de clave primaria y
cada atributo `#[rustango(...)]`. Para *consultar* los modelos una vez declarados,
consulta el [recetario del ORM](orm.md).

[![Modelos en Rustango: una struct #[derive(Model)] asigna tipos de campo Rust a columnas por dialecto, la clave primaria puede ser un Auto<i64> autoincremental o una clave personalizada asignada por la aplicación, y el derive genera SCHEMA + objects() + save/find](../img/models.png)](../img/models.png)

> **¿Un término aquí es nuevo para ti?** *model*, *primary key*, *foreign key*,
> *migration*, *nullable* — consulta el [glosario](glossary.md).

> **Fuente:** `rustango::Model` (`#[derive(Model)]`), `rustango::core`
> (el trait `Model`, `ModelSchema`, `FieldType`, `Auto`, `ForeignKey`), y las
> asignaciones de tipos por dialecto en `rustango::sql::{dialect, mysql, sqlite}` —
> siempre compilados (elige una característica de backend: `postgres` / `mysql` /
> `sqlite`).
>
> **Versión ejecutable:** los round-trips de tipos de campo, la PK personalizada y los
> fragmentos de SCHEMA están copiados de
> [`models_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/models_doc.rs)
> (`cargo test -p rustango --features sqlite --test models_doc`).

## Tabla de contenidos

- [Anatomía de un modelo](#anatomía-de-un-modelo)
- [Tipos de campo](#tipos-de-campo) · [Tipos exclusivos de PostgreSQL](#tipos-exclusivos-de-postgresql)
- [Claves primarias](#claves-primarias) — [PKs personalizadas](#claves-primarias-personalizadas) · [compuestas](#claves-primarias-compuestas)
- [Relaciones](#relaciones)
- [Atributos de campo comunes](#atributos-de-campo-comunes)
- [Índices y restricciones](#índices-y-restricciones)
- [Atributos de modelo comunes](#atributos-de-modelo-comunes)
- [La API generada](#la-api-generada) — [save vs insert](#save-vs-insert)
- [Referencia completa de atributos](#referencia-completa-de-atributos)
- [Véase también](#véase-también)

---

## Anatomía de un modelo

```rust
use rustango::{Auto, Model};
use chrono::{DateTime, Utc};

#[derive(Model, Clone, Debug)]
#[rustango(table = "posts", display = "title")]   // model-level attributes
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,                            // field-level attributes

    #[rustango(max_length = 200)]
    pub title: String,

    pub body: String,

    #[rustango(fk = "authors", on = "id")]
    pub author_id: i64,

    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

A partir de esa única declaración el derive genera:

- el **esquema** (`Post::SCHEMA` — nombre de tabla, columnas, tipos, la PK) que leen las
  migraciones y el admin;
- un punto de entrada de consultas, **`Post::objects()`**, que devuelve un
  `QuerySet<Post>`;
- **constantes de campo tipadas** (`Post::title`, `Post::author_id`) para filtros
  verificados en compilación — `Post::objects().where_(Post::author_id.eq(42))`;
- métodos de fila — **`save`**, **`find`**, **`delete`** y más (consulta
  [la API generada](#la-api-generada)).

El nombre de la tabla toma por defecto el nombre de la struct en snake_case (`BlogPost` pasa a ser `blog_post`) si omites `table`; los
nombres de columna toman por defecto el nombre del campo en snake_case a menos que
establezcas `column`.

---

## Tipos de campo

El tipo Rust del campo determina su tipo de columna en la base de datos. Rustango asigna
cada tipo por dialecto, de modo que el mismo modelo funciona en PostgreSQL, MySQL y
SQLite:

| Tipo Rust | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| `i16` | `SMALLINT` | `SMALLINT` | `INTEGER` |
| `i32` | `INTEGER` | `INT` | `INTEGER` |
| `i64` | `BIGINT` | `BIGINT` | `INTEGER` |
| `f32` | `REAL` | `FLOAT` | `REAL` |
| `f64` | `DOUBLE PRECISION` | `DOUBLE` | `REAL` |
| `bool` | `BOOLEAN` | `TINYINT(1)` | `INTEGER` (0/1) |
| `String` | `TEXT` | `LONGTEXT` | `TEXT` |
| `String` + `max_length = N` | `VARCHAR(N)` | `VARCHAR(N)` | `TEXT` |
| `chrono::DateTime<Utc>` | `TIMESTAMPTZ` | `DATETIME(6)` | `TEXT` (ISO-8601) |
| `chrono::NaiveDate` | `DATE` | `DATE` | `TEXT` |
| `chrono::NaiveTime` | `TIME` | `TIME(6)` | `TEXT` |
| `uuid::Uuid` | `UUID` | `CHAR(36)` | `TEXT` |
| `serde_json::Value` | `JSONB` | `JSON` | `TEXT` |
| `rust_decimal::Decimal` | `NUMERIC` | `DECIMAL(65,28)` | `NUMERIC` |
| `Decimal` + `max_digits = P, decimal_places = S` | `NUMERIC(P,S)` | `DECIMAL(P,S)` | `NUMERIC(P,S)` |
| `Vec<u8>` | `BYTEA` | `LONGBLOB` | `BLOB` |
| `Option<T>` | `T NULL` | `T NULL` | `T` (nullable) |

`Option<T>` es la forma de hacer que una columna sea **nullable** — un campo que no es
`Option` es `NOT NULL`. Todos estos hacen un round-trip a través de `save` → `find`,
verificado de extremo a extremo:

```rust
#[derive(Model, Debug, Clone)]
#[rustango(table = "gadget")]
pub struct Gadget {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    pub qty: i64,
    pub active: bool,
    pub note: Option<String>,        // nullable
    pub made_at: DateTime<Utc>,
    pub meta: serde_json::Value,     // JSON
}
```

> **Precisión decimal.** El `NUMERIC` de PostgreSQL es de precisión arbitraria; MySQL usa
> `DECIMAL(65,28)` (cabe cualquier valor `rust_decimal`); SQLite
> usa afinidad `NUMERIC`, que guarda unos 15 dígitos significativos: un valor más largo
> (`12345678901234567.89`) se redondea al escribir, sin error. También pierde los ceros
> finales: `12.50` se lee como `12.5` y `100.00` como `100`. MySQL lee igual: su columna
> rellena hasta 28 decimales, que rustango recorta. PostgreSQL conserva la escala escrita;
> formatea con `round_dp` o `{:.2}` donde importen los dígitos. Para valores más anchos,
> usa PostgreSQL o MySQL. Usa `rust_decimal::Decimal` para dinero, nunca `f64`.
>
> Un campo `Decimal` necesita `rust_decimal` en tu propio `Cargo.toml`
> (`rust_decimal = "1"`): rustango no lo reexporta.
>
> **Escala fija.** `#[rustango(max_digits = 10, decimal_places = 2)]` da la columna de
> arriba y lee cada valor con 2 decimales en todos los backends: `12.5` se lee como
> `12.50` en `find`, `values`, `SUM`/`MIN`/`MAX` y JSON. Una escritura con más de
> 2 decimales o más de 8 dígitos enteros se rechaza, no se redondea. Pon los dos o
> ninguno; `max_digits` va de 1 a 28. Cambiarlos es una migración.

### Tipos exclusivos de PostgreSQL

Estos se asignan a tipos de columna nativos de PostgreSQL y **no tienen equivalente en
MySQL/SQLite** — el escritor de migraciones emite `TEXT` allí para mantener la validez,
pero leerlos/escribirlos produce un error en tiempo de ejecución en esos backends. Úsalos
solo en despliegues de PostgreSQL:

| Tipo Rust | PostgreSQL | Notas |
|---|---|---|
| `Array<T>` | `text[]` / `integer[]` / `bigint[]` | arrays nativos |
| `Range<T>` | `int4range` / `int8range` / `numrange` / `daterange` / `tstzrange` | tipos de rango |
| `HStore` | `hstore` | mapa plano string→string (necesita la extensión) |
| `Vector` + `#[rustango(vector(dims = N))]` | `vector(N)` | embeddings de pgvector |
| `Point` + `#[rustango(geometry(srid = N))]` | `geometry(Point, N)` | PostGIS |

### Tipos de columna propios (casts)

Un campo de tipo `Cast<C>` guarda el valor que usas en Rust y lo almacena como `TEXT` simple mediante la conversión `C`, así que funciona en todos los backends. Necesita la característica `casts` (en `batteries`). El `EncryptedString` incluido sella el valor con `RUSTANGO_SECRET_KEY` (rotación: ver [bases de datos de tenant](tenant-databases.md)), y el campo cuenta como credencial: el admin lo enmascara.

```rust
use rustango::orm::casts::{Cast, CastError, CastValue, EncryptedString};

#[derive(Model)]
#[rustango(table = "patient")]
pub struct Patient {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(secret, max_length = 255)]
    pub ssn: Cast<EncryptedString>,   // texto cifrado en la columna
}

let p = Patient { id: Auto::default(), ssn: Cast::new("123-45-6789".to_owned()) };
let plain: &String = &p.ssn;          // `Cast` hace deref al valor; `into_inner()` lo extrae
```

Para tu propia conversión, implementa `CastValue` en un tipo marcador: `to_db` no puede fallar, `from_db` puede devolver un `CastError` (la lectura falla entonces con `ColumnDecode`). Escribe el campo como `Cast<MyCast>` u `Option<Cast<MyCast>>`; el derive reconoce un cast por el nombre `Cast`, así que escríbelo completo y no lo ocultes tras un alias de tipo.

```rust
pub enum Shout {}

impl CastValue for Shout {
    type Value = String;
    fn to_db(v: &String) -> String { v.to_uppercase() }
    fn from_db(s: &str) -> Result<String, CastError> { Ok(s.to_owned()) }
}
```

---

## Claves primarias

Marca un campo con `#[rustango(primary_key)]`. Un modelo sin clave primaria
sigue compilando y se puede consultar, pero el derive omite todos los métodos de fila
basados en la PK (`save`, `find`, `delete`, `refresh_from_db`, …).

La PK **por defecto y más común** es un entero de 64 bits autoincremental, declarado como
`Auto<i64>`:

```rust
#[rustango(primary_key)]
pub id: Auto<i64>,
```

**Semántica de `Auto<T>`.** Un campo `Auto<T>` es o bien `Unset` (el valor que asignará
la BD) o `Set(v)`. Al insertar, una PK `Unset` se omite de la lista de columnas para que
la base de datos la genere, luego el valor se vuelve a leer (`RETURNING` en
PostgreSQL/SQLite, `LAST_INSERT_ID()` en MySQL) y se almacena en tu struct:

```rust
let mut g = Gadget { id: Auto::default(), /* … */ };   // Unset
g.save(&pool).await?;                              // DB assigns the id
let new_id = g.id.get().copied().unwrap();             // now populated
```

Los tipos internos de `Auto<T>` admitidos son `i32`, `i64`, `Uuid` y
`DateTime<Utc>` (la base de datos lo rellena con la hora actual, como en el
campo `auto_now_add` de arriba).

### Claves primarias personalizadas

La PK no tiene por qué ser un entero autoincremental. Cualquier tipo que se asigne a una
columna puede ser la PK; tú mismo asignas el valor:

| Declaración de PK | Tipo de columna | Quién la asigna |
|---|---|---|
| `Auto<i64>` *(por defecto)* | `BIGSERIAL` / `BIGINT AUTO_INCREMENT` / `INTEGER … AUTOINCREMENT` | base de datos |
| `Auto<i32>` | `SERIAL` / `INT AUTO_INCREMENT` / `INTEGER …` | base de datos |
| `Auto<Uuid>` + `auto_uuid` | `UUID` | lado Rust (`uuid v4`) |
| `Auto<Uuid>` + `default_uuid_v7` | `UUID` | lado Rust (`uuid v7` ordenable) |
| `String` + `primary_key` | `VARCHAR(N)` / `TEXT` | tú (aplicación) |
| `Uuid` + `primary_key` | `UUID` / `CHAR(36)` / `TEXT` | tú (aplicación) |
| `i64` / `i32` + `primary_key` | `BIGINT` / `INTEGER` | tú (aplicación) |

Una **clave natural de tipo string** (por ejemplo, un código de cupón) — ten en cuenta
que proporcionas el valor e insertas con [`insert`](#save-vs-insert), ya que no hay
un `Auto::Unset` que `save` pueda detectar:

```rust
#[derive(Model, Debug, Clone)]
#[rustango(table = "coupon")]
pub struct Coupon {
    #[rustango(primary_key, max_length = 32)]
    pub code: String,        // you assign this
    pub discount: i64,
}

let c = Coupon { code: "SAVE10".into(), discount: 10 };
c.insert(&pool).await?;                       // explicit INSERT
let back = Coupon::find_or_fail("SAVE10".to_string(), &pool).await?;   // look up by the string PK
```

**Renombra la columna de la PK** con `column` (el campo Rust sigue siendo `number`, la
columna SQL es `account_no`):

```rust
#[rustango(primary_key, column = "account_no")]
pub number: i64,
```

```rust
// Introspect it via the schema:
let pk = Account::SCHEMA.primary_key().unwrap();
assert_eq!(pk.name, "number");        // Rust field
assert_eq!(pk.column, "account_no");  // SQL column
```

**Las claves primarias UUID** generan el valor en el lado Rust: `auto_uuid` da un v4
aleatorio, `default_uuid_v7` un v7 ordenable por tiempo (mejor para la localidad de
índice):

```rust
#[rustango(primary_key, auto_uuid)]
pub id: Auto<uuid::Uuid>,
```

Un `INSERT` en crudo que omite una columna `auto_uuid` recibe el `DEFAULT` de la base: un v4 en Postgres y
SQLite, pero el `UUID()` de MySQL es un v1 (basado en la hora y el host). También lo son los valores que una
migración de MySQL rellena al añadir esa columna. `default_uuid_v7` genera los ids en Rust, en todos los backends.

### Claves primarias compuestas

Las claves primarias nativas de varias columnas **no están soportadas** — exactamente un
campo puede ser `primary_key`. El patrón provisto es una PK subrogada `Auto<i64>` más una
restricción de unicidad compuesta declarada, que es equivalente en términos de índice:

```rust
#[derive(Model)]
#[rustango(table = "line_item", unique_together = "invoice_id, line_no")]
pub struct LineItem {
    #[rustango(primary_key)]
    pub id: Auto<i64>,        // surrogate PK
    pub invoice_id: i64,
    pub line_no: i32,         // (invoice_id, line_no) is unique together
}
```

Busca las filas con
`.where_(LineItem::invoice_id.eq(..)).where_(LineItem::line_no.eq(..))`.

---

## Relaciones

Una columna de clave foránea se llama como su campo, sin añadir sufijo. Un campo simple
`author_id: i64` da la columna `author_id`; un campo tipado
`author: ForeignKey<Author>` da la columna `author`:

```rust
use rustango::sql::ForeignKey; // not in the prelude

// Plain FK column — store the parent's id:
#[rustango(fk = "authors", on = "id")]
pub author_id: i64,

// Typed FK — lazy-loads the parent on demand. The column is `author`:
pub author: ForeignKey<Author>,
```

Usa el nombre de la columna donde nombres columnas, por ejemplo
`unique_together = "author, slug"` para el campo tipado. Pon `column = "author_id"`
en el campo si quieres el sufijo. Los querysets toman el nombre del campo: `filter("author", 1)`,
`order_by`, `distinct_on` (ver [Nombres de campo y de columna](orm.md#nombres-de-campo-y-de-columna)).

`ForeignKey<T>` toma por defecto `i64` como tipo de clave; si la PK del padre es de un
tipo distinto, nómbralo: `ForeignKey<User, String>`. Para apuntar a una columna
única que no es la PK, nómbrala como tercer parámetro, con el nombre del campo Rust:
`ForeignKey<Country, String, rustango::col!(Country::code)>`; `col!` solo nombra un campo `primary_key` o `unique`, y `on = "…"` en un campo `ForeignKey` es un error de compilación. Un modelo puede apuntar a sí mismo:
`parent: Option<ForeignKey<Self>>` (o su propio nombre). Uno-a-uno usa `#[rustango(o2o = "parent_table")]`;
muchos-a-muchos es una tabla separada — consulta
[Recetario del ORM → Muchos-a-muchos](orm.md#muchos-a-muchos). Carga de forma anticipada las
filas relacionadas con `select_related` (también en la guía del ORM).

### Muchos-a-muchos a través de un modelo

Si las filas de enlace necesitan un `id`, columnas extra o consultas propias,
nombra un modelo en `through` en lugar de una tabla. Ese modelo es dueño de la
tabla; `dbmigrate make` no crea una tabla intermedia propia.

```rust
#[derive(Model, Clone)]
#[rustango(table = "shop_book", m2m(name = "tags", to = "shop_tag",
    through = BookTag, src = "book_id", dst = "tag_id"))]
pub struct Book { #[rustango(primary_key)] pub id: Auto<i64> }

#[derive(Model, Clone)]
#[rustango(table = "shop_book_tag", unique_together = "book_id, tag_id")]
pub struct BookTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(on_delete = "cascade")]
    pub book_id: ForeignKey<Book>,
    #[rustango(on_delete = "cascade")]
    pub tag_id: ForeignKey<Tag>,
    #[rustango(max_length = 20, default = "'member'")]
    pub role: String,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
}
```

El derive comprueba el modelo al compilar: `src` es una `ForeignKey` a la
clave primaria de este modelo (una columna entera al menos igual de ancha),
`dst` una `ForeignKey` a la tabla `to`, ambas con `on_delete = "cascade"`; una clave
única cubre el enlace (`unique_together`); toda otra columna tiene un valor
por defecto, es `Option<..>`, `Auto<..>` o `auto_now(_add)`; sin
`soft_delete` ni ámbitos globales; `dst` es una clave entera, `String` o
`Uuid`. Que `dst` apunte a la clave primaria del modelo destino lo comprueban
`dbmigrate make` y `check`.

`book.tags_m2m()` funciona como con una tabla intermedia simple. `set` solo
borra los enlaces que se van e inserta los nuevos; un enlace que se queda
conserva su `id` y sus columnas. Los valores extra se ponen en el modelo
(`BookTag { .. }.insert(&pool)`). Un `through` de texto hacia una tabla de la
que es dueño un modelo lo rechazan `dbmigrate make` y `check`.

Una tabla intermedia ya creada tiene la clave primaria `(book_id, tag_id)`;
ambos motores rechazan cambiarla a un modelo con `id` en lugar de borrar la
tabla. Mover la clave a mano (`raw_sql`, por base de datos) se describe en la
la sección
[Cambiar una tabla de unión existente a un modelo through](#cambiar-una-tabla-de-unión-existente-a-un-modelo-through).

### Cambiar una tabla de unión existente a un modelo through

Una tabla de unión que `dbmigrate make` ya creó tiene la clave primaria `(book_id, tag_id)`; un modelo through con `id` necesita otra, y ninguna operación de migración mueve una clave primaria. Ambos motores rechazan el cambio en lugar de borrar la tabla. Un proyecto que ejecutó `make` con un modelo y un simple `through = "table"` en una tabla (ese estado antes escribía la unión desnuda) recibe el mismo rechazo. Mueve la clave a mano en una operación `raw_sql` y deja que `make` escriba el resto:

- PostgreSQL: `ALTER TABLE shop_book_tag ADD COLUMN id BIGINT GENERATED BY
  DEFAULT AS IDENTITY; CREATE UNIQUE INDEX shop_book_tag_link ON
  shop_book_tag (book_id, tag_id); ALTER TABLE shop_book_tag DROP CONSTRAINT
  shop_book_tag_pkey, ADD PRIMARY KEY (id);`
- MySQL, en una sola sentencia (la FK necesita su índice todo el tiempo):
  `ALTER TABLE shop_book_tag DROP PRIMARY KEY, ADD COLUMN id BIGINT
  AUTO_INCREMENT PRIMARY KEY FIRST, ADD UNIQUE KEY shop_book_tag_link
  (book_id, tag_id);`
- SQLite: crea la tabla nueva, `INSERT INTO new (book_id, tag_id) SELECT
  book_id, tag_id FROM shop_book_tag`, borra la vieja y renombra.

Mantener la unión simple siempre es válido: deja `through = "table"`.

---

## Atributos de campo comunes

`#[rustango(...)]` sobre un campo. Los que usarás constantemente:

| Atributo | Ejemplo | Efecto |
|---|---|---|
| `primary_key` | `#[rustango(primary_key)]` | marca la PK |
| `max_length = N` | `#[rustango(max_length = 200)]` | `VARCHAR(N)` + comprobación de longitud en escritura |
| `max_digits = P, decimal_places = S` | `#[rustango(max_digits = 10, decimal_places = 2)]` | `NUMERIC(P,S)` en un `Decimal`, leído con escala `S`, rechaza dígitos de más |
| `default = "…"` | `#[rustango(default = "'draft'")]` | valor por defecto de columna en la BD (SQL en bruto: texto entre comillas, `'draft'`; una palabra suelta o un no-número en un campo numérico es un error de compilación) |
| `unique` | `#[rustango(unique)]` | restricción de unicidad sobre la columna |
| `choices = "…"` | `#[rustango(choices = "draft:Draft, published:Published")]` | valores enumerados (`value:Label`); `<select>` del admin + validación |
| `text_enum` | `#[rustango(text_enum, max_length = 16)]` | el campo es un enum de Rust guardado como texto; ver [Campos enum](#campos-enum-guardados-como-texto) |
| `auto_now_add` | `#[rustango(auto_now_add)]` | establecer a ahora en la **inserción** (en un `Auto<DateTime<Utc>>`) |
| `auto_now` | `#[rustango(auto_now)]` | establecer a ahora en **cada guardado** |
| `column = "…"` | `#[rustango(column = "account_no")]` | renombrar la columna SQL |
| `Option<T>` | `pub note: Option<String>` | columna nullable (no existe un atributo `null`) |
| `min` / `max` | `#[rustango(min = 0, max = 100)]` | validación de rango en escritura |
| `blank` / `editable` | `#[rustango(editable = false)]` | comportamiento en formulario/admin |
| `db_comment = "…"` | `#[rustango(db_comment = "cents")]` | COMMENT de columna |

INSERT y UPDATE comprueban estas reglas en valores literales. Un valor
`set_expr(F(..))` lo calcula la base de datos, así que no se comprueba.

`choices`, `default`, `auto_now_add` y borrado lógico juntos (todos verificados):

```rust
#[rustango(max_length = 20, default = "'draft'", choices = "draft:Draft, published:Published")]
pub status: String,
#[rustango(auto_now_add)]
pub created_at: Auto<DateTime<Utc>>,
#[rustango(soft_delete)]
pub deleted_at: Option<DateTime<Utc>>,
```

### Campos enum guardados como texto

Si el código decide según el valor, usa un enum en lugar de `choices`. Deriva
`TextEnum` en un enum sin datos y marca el campo con `text_enum`:

```rust
use rustango::core::TextEnum as _; // para `.as_str()`

#[derive(rustango::TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")] // también lowercase, kebab-case, SCREAMING_SNAKE_CASE
pub enum Status {
    Draft,
    #[text_enum(rename = "live", alias = "published", label = "Published")]
    Live,
}

#[derive(Model)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(text_enum, max_length = 16, default = "'draft'")]
    pub status: Status,
    #[rustango(text_enum, max_length = 16)]
    pub review: Option<Status>,
}

let live = Post::objects().where_(Post::status.eq(Status::Live)).fetch(&pool).await?;
```

- La columna es texto simple (`VARCHAR(max_length)`) en cada backend.
  `max_length` es obligatorio y debe caber el valor guardado más largo; un
  `default` es un nombre guardado entre comillas simples. Ambos se comprueban al compilar.
- El derive también da `Display`, `FromStr` y serde como la cadena guardada. No
  derives serde además en el enum.
- El formulario del admin, la validación de formularios y el `enum` de OpenAPI
  ofrecen los nombres guardados (`choices` sale de las variantes). `choices`,
  `blank`, `citext` y `validators` se rechazan en el campo.
- Una lectura rechaza un valor guardado que ninguna variante nombra, de forma exacta
  y distinguiendo mayúsculas: la fila falla con un error `ColumnDecode` cuya fuente es
  `UnknownVariant`. Una cadena vacía es uno de esos valores, no `None`. Un `alias` se
  lee como su variante; guardar escribe de nuevo el nombre guardado.
- La collation por defecto de MySQL no distingue mayúsculas: un filtro allí encuentra
  `Draft` para `draft`, y la lectura de esa fila falla después.
- Para añadir una variante a un sistema en producción, publica primero el código que
  la lee y el que la escribe en una versión posterior.

---

## Índices y restricciones

Declarados sobre el **modelo**:

```rust
#[rustango(
    table = "posts",
    index("status, published_at"),                 // composite btree index
    unique_together = "author_id, slug",           // multi-column unique
    check(name = "qty_nonneg", expr = "qty >= 0"), // CHECK constraint
)]
```

- **`index(...)`** — un índice btree por defecto; elige un método para PostgreSQL con
  `index("body", method = "gin")` (también `gist`, `brin`, `hash`, `bloom`,
  `spgist`).
- **`unique_together` / `index_together`** — de varias columnas único / no único.
- **Índices parciales** — `unique_when(...)` / `index_when(...)` añaden una condición
  `WHERE`.
- **`check(name, expr)`** — una restricción CHECK; **`exclude(...)`** es una restricción
  EXCLUDE de PostgreSQL.

---

## Atributos de modelo comunes

`#[rustango(...)]` sobre la struct:

| Atributo | Ejemplo | Efecto |
|---|---|---|
| `table = "…"` | `table = "posts"` | nombre de tabla (por defecto el nombre de la struct en snake_case) |
| `display = "…"` | `display = "title"` | el campo mostrado cuando se referencia una fila (etiquetas FK, admin) |
| `app = "…"` | `app = "blog"` | agrupa el modelo bajo una app |
| `default_order = "…"` | `default_order = "-created_at"` | orden por defecto para las consultas |
| `default_permissions` | `default_permissions = "add, change"` | qué autopermisos crear |
| `soft_delete` *(campo)* | `#[rustango(soft_delete)] deleted_at: Option<…>` | habilitar borrado lógico (marcar, no eliminar) |
| `audit(track = "…")` | `audit(track = "title, status")` | registrar el historial de cambios por fila |
| `scope = "…"` | `scope = "tenant"` | ámbito de multi-tenancy (registro vs inquilino) |
| `admin(...)` | `admin(list_display = "…")` | configuración de la UI del admin — consulta [el admin](admin.md) |

---

## La API generada

`#[derive(Model)]` implementa el trait `Model` (`Post::SCHEMA`) y genera:

- **`Post::objects()`** → un `QuerySet<Post>` para filtrar,
  ordenar y obtener (el [recetario del ORM](orm.md) cubre la API de consultas).
- **Constantes de campo tipadas** — `Post::title`, `Post::author_id` — usadas en
  `.where_(Post::author_id.eq(42))` para filtros verificados en compilación.
- **Escritores** — `save` (INSERT o UPDATE), `insert` (inserción explícita),
  `save_if` y `delete`, con sus formas `_on` / `_tx`, todos con
  `rustango::sql::Pool` en cada backend. Son métodos inherentes.
- **Atajos**, en traits de `rustango::prelude` (`use rustango::prelude::*;`):
  - `ModelShortcuts`, cada modelo: `all`, `count`, `exists`, `first`,
    `paginate`, `bulk_insert`, `bulk_upsert` …
  - `PkShortcuts`, modelos con clave primaria: `find(pk, &pool)` → `Option<Self>`;
    `find_or_fail(pk, &pool)` → `Self` (error si no existe); `find_many(pks, &pool)`;
    `find_or_insert(...)`; `refresh_from_db`; `save_partial(&["title"], &pool)`
    (actualiza solo algunas columnas) …
  - `SoftDeleteShortcuts`, con borrado lógico: `soft_delete`, `restore`,
    `force_delete`; ver también `QuerySet::active()` / `with_trashed()` / `only_trashed()`.

  Un campo o tu propio método con el mismo nombre gana: con un campo `count`,
  `Post::count` es la columna y `<Post as ModelShortcuts>::count(&pool)` el atajo.

### save vs insert

Esto confunde a la gente, así que vale la pena decirlo con claridad:

| Método | Comportamiento |
|---|---|
| `save(&mut self, &pool)` | **INSERT** si la PK `Auto` está `Unset`, de lo contrario **UPDATE** |
| `insert(&mut self, &pool)` (`&self` sin campo `Auto`) | siempre **INSERT** |

Para la PK `Auto<i64>` por defecto, `save` hace lo correcto automáticamente. Para una
**PK asignada por la aplicación** (un `String`/`Uuid` que estableces tú mismo), no hay un
estado `Unset` — así que `save` siempre hace un UPDATE, y una PK sin fila falla con
`RowNotFound`. Usa **`insert`** para insertar una fila totalmente nueva con una PK
personalizada (verificado en el test de respaldo).

---

## Referencia completa de atributos

Cada clave `#[rustango(...)]` que acepta el derive. Las comunes se cubren arriba; esta es
la lista completa, incluyendo las avanzadas/específicas de PostgreSQL.

### A nivel de modelo (sobre la struct)

| Atributo | Valor | Efecto |
|---|---|---|
| `table` | `"name"` | nombre de tabla |
| `display` | `"field"` | etiqueta legible para una fila |
| `app` | `"name"` | agrupación por app |
| `default_order` | `"-field"` | orden por defecto |
| `default_permissions` | `"add, change, delete, view"` | autopermisos a crear |
| `default_related_name` | `"posts"` | nombre del accesor inverso en el padre |
| `base_manager_name` | `"all_objects"` | nombre del manager base (sin filtrar) |
| `manager_fn` | `"published"` | añadir un accesor de manager más allá de `objects()` |
| `get_latest_by` | `"created_at"` | columna por defecto para `latest()`/`earliest()` |
| `order_with_respect_to` | `"parent"` | ordenación de las filas hijas relativa al padre |
| `index(...)` | `"cols"`, then `unique`, `name`, `method` | índice secundario (btree/gin/gist/brin/hash/bloom/spgist) |
| `unique_together` | `"a, b"` | restricción de unicidad compuesta |
| `index_together` | `"a, b"` | índice no único compuesto |
| `unique_when(...)` / `index_when(...)` | columnas + `condition` | índice parcial (condicional) |
| `check(...)` | `name`, `expr` | restricción CHECK |
| `exclude(...)` | especificación de operador | restricción EXCLUDE de PostgreSQL |
| `audit(track = "…")` | lista de campos | historial de cambios por fila |
| `scope` | `"tenant"` / `"registry"` | ámbito de multi-tenancy |
| `proxy` | flag | modelo proxy (comparte la tabla de otro) |
| `temporary` | flag | una tabla temporal en una conexión; su `table` debe empezar por `tmp_` (ver [tablas temporales](orm.md#tablas-temporales)) |
| `access` | `"open"` / `"admin_only"` / `"own_pages"` / `"never"` | qué superficies genéricas pueden servir la tabla: cualquiera (admin, ViewSet, vista de plantilla), solo el admin, ninguna salvo las [vistas propias del admin](admin.md) que registres para ella, o ninguna |
| `global_scope(name, apply = fn)` | nombre + fn | filtro aplicado automáticamente a querysets y atajos, no a los métodos de instancia por PK ni a `truncate` |
| `through(...)` | especificación de relación | accesor de relación through personalizado |
| `reverse_has(...)` / `generic_has(...)` | especificación de relación | accesor inverso has-many / inverso de FK genérica |
| `required_db_features` / `required_db_vendor` | lista / proveedor | restricciones de validación de despliegue |
| `db_table_comment` | `"…"` | COMMENT de tabla (Postgres, MySQL; SQLite no tiene) |
| `admin(...)` | opciones de admin | configuración de la UI del admin (consulta [admin.md](admin.md)) |
| `fk_composite(...)` / `generic_fk(...)` | especificación | FK compuesta / FK genérica (content-type) |
| `m2m(...)` / `generic_m2m(...)` | especificación | relación muchos-a-muchos / muchos-a-muchos genérica |
| `managed` | `true` / `false` | `false` = la tabla es tuya; las migraciones la omiten |
| `schema` | `"other_db"` | la tabla está en otra base de datos (MySQL) o en un esquema del mismo servidor; las consultas la nombran `other_db.table`. Con `[tenancy.schema_aliases]` es un nombre lógico que cada tenant resuelve; ver [Tablas en otra base de datos](#tablas-en-otra-base-de-datos) |
| `view` | flag | el modelo lee una vista de la base de datos |
| `permissions` | flag / `true` / `false` | activa (o desactiva) los permisos generados |
| `extra_permissions` | `"codename:Label, …"` | codenames de permiso adicionales |
| `verbose_name` / `verbose_name_plural` | `"Label"` | nombre legible del modelo en admin/formularios |

### Tablas en otra base de datos

La conexión de un tenant apunta a una base de datos. Cuando algunas de sus
tablas viven en una base de datos hermana del mismo servidor MySQL, nómbrala
con `schema`:

```rust
#[derive(Model)]
#[rustango(table = "metadata_entity_types", schema = "entity_config", managed = false)]
pub struct MetadataEntityType {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 255)]
    pub name: String,
}
```

Cada consulta nombra la tabla `` `entity_config`.`metadata_entity_types` ``
allí donde es el destino del FROM, del JOIN o de la escritura, así que los
querysets, las relaciones (`select_related`, las FK desde tus propias tablas),
los ViewSets, el admin y los permisos funcionan sobre ella como sobre cualquier
otro modelo. Las columnas mantienen la forma simple
`metadata_entity_types.column`; una tabla calificada se sigue exponiendo con su
propio nombre. Postgres lee `schema` como un esquema y SQLite como una base de
datos adjunta, con el mismo SQL.

Sin regla el nombre es fijo: cada tenant lee el mismo `entity_config`. Eso
sirve para despliegues en los que el servidor de cada tenant tiene los mismos
nombres de base de datos.

#### Nombres por tenant: `[tenancy.schema_aliases]`

El valor de `schema` puede ser un nombre lógico que cada tenant resuelve a su propia base. La regla, los nombres compartidos, las ayudas para SQL en bruto y los límites están en una sola página: [Alias de esquema](schema-aliases.md).

### A nivel de campo (sobre un campo)

| Atributo | Valor | Efecto |
|---|---|---|
| `primary_key` | flag | marca la PK |
| `column` | `"name"` | renombrar la columna SQL |
| `max_length` | `N` | `VARCHAR(N)` + validación de longitud |
| `max_digits` / `decimal_places` | `P` / `S` | `NUMERIC(P,S)` en un `Decimal`: leído con escala `S`, dígitos de más rechazados |
| `default` | `"sql literal"` | DEFAULT de columna |
| `unique` | flag | restricción de unicidad |
| `index` / `index(...)` | flag, o `unique`, `name`, `method` | índice de una sola columna sobre este campo |
| `choices` | `"v:Label, …"` | valores enumerados |
| `text_enum` | flag | el tipo del campo es un `TextEnum`, guardado como texto; requiere `max_length` |
| `min` / `max` | número | validación de rango |
| `blank` | flag | permitir vacío en formularios/admin |
| `editable` | `true`/`false` | editabilidad en formulario/admin |
| `secret` | flag o `= false` | credencial: las vistas de plantilla solo la muestran si una vista la lista, el admin siempre la enmascara; nombres como `passwd`, `encryption_key`, `*_token` también cuentan; `secret = false` excluye un nombre |
| `verbose_name` | `"Label"` | etiqueta legible del campo en formularios/admin |
| `help_text` | `"…"` | texto de ayuda bajo el widget de formulario/admin |
| `validators` | `"name, name"` | validadores con nombre a ejecutar en este campo |
| `related_name` | `"posts"` | nombre del accesor inverso en el destino de la FK; `"+"` para ninguno (un destino de otro crate) |
| `auto_now` | flag | establecer a ahora en cada guardado |
| `auto_now_add` | flag | establecer a ahora en la inserción |
| `soft_delete` | flag | marca la marca de tiempo de borrado suave (`Option<DateTime<Utc>>`) |
| `auto_uuid` | flag | UUID v4 del lado Rust (en `Auto<Uuid>`) |
| `default_uuid_v7` | flag | UUID v7 ordenable del lado Rust |
| `fk` + `on` | `"table"`, `"col"` | columna de clave foránea |
| `on_delete` | `"cascade"` / `"restrict"` / `"set_null"` / `"set_default"` / `"no_action"` | acción `ON DELETE` de la FK |
| `o2o` | `"table"` | FK uno-a-uno a esa tabla |
| `generated_as` | `"expr"` | columna computada (generada) por la BD |
| `citext` | flag | texto insensible a mayúsculas: `CITEXT` en PostgreSQL, `TEXT COLLATE NOCASE` en SQLite, una collation insensible a mayúsculas en MySQL |
| `vector(dims = N)` | `N` | dimensión de pgvector |
| `geometry(srid = N)` | `N` | id de referencia espacial de PostGIS |
| `db_comment` | `"…"` | COMMENT de columna |

---

## Véase también

- [Recetario del ORM](orm.md) — consultas, filtros, agregaciones, joins, transacciones
  (qué hacer con un modelo una vez declarado).
- [Serializadores](serializers.md) — dar forma a un modelo en JSON para una API.
- [El admin](admin.md) — el bloque `admin(...)` y la UI generada.
- [Scaffolding](scaffolding.md) · [CLI `manage`](manage.md) — generar un modelo y su
  migración.
