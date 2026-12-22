# Recetario del ORM

Patrones para el ORM de **Rustango** más allá de lo básico. Si ya has trabajado con algún ORM, las formas que verás aquí te resultarán familiares. La mayoría de los ejemplos asumen que ya tienes un modelo `Post` de `Getting Started`.

> **Vídeo de demostración:** [Lo básico del ORM en 10 minutos](https://www.youtube.com/watch?v=a9NGnQnMP3U) (en inglés): modelos con validaciones, un índice y una clave UUID, migraciones, consultas, filas relacionadas y prefetch, agregados, actualizaciones y una transacción.

[![Consultas del ORM verificadas por tipos: filtros encadenados, ordenamiento, límites y agregación — todo sin SQL crudo](../img/orm.png)](../img/orm.png)

> **Fuente:** `rustango::sql` (`QuerySet`, la macro `Q!` / el builder `query::Q`) y la
> API de consulta de `#[derive(Model)]` — siempre compilada; elige una característica de backend
> (`postgres` / `mysql` / `sqlite`).
>
> **Versión ejecutable:** los patrones aquí se ejecutan en el ejemplo probado
> [`orm_cookbook`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/orm_cookbook).
>
> **¿Nuevo con algún término de aquí?** El [glosario](glossary.md) define *model*, *queryset*,
> *pool* y *migración* en lenguaje sencillo.

Algunos términos de Rust se repiten a lo largo del documento. `&pool` es una referencia compartida a un pool de conexiones — aquí un `rustango::sql::Pool`, el enum multi-backend que reciben `fetch`, `count` y los writers (`save`, `insert`, `delete`). Los métodos `_on` reciben cualquier `SqlExecutor`: ese `&pool`, una conexión retenida o una transacción abierta. `sql::Pool` no tiene `begin()`; sus puntos de entrada de transacción son `transaction_pool` y `atomic`. `.await` ejecuta una llamada asíncrona y espera el resultado. `Option<T>` es un valor que puede estar presente (`Some`) o ausente (`None`) — el null de Rust. `Result` es éxito-o-error; el `?` al final de una llamada retorna anticipadamente ante un error. `Auto<i64>` es una primary key autoincremental que está o bien `Set` (cargada desde la BD) o bien `Unset` (aún no insertada).

## Novedades recientes

Las versiones recientes añadieron un lote de características que aún no están integradas en cada una de las secciones de abajo. Referencias rápidas:

- **Macro `Q!` + builder en tiempo de ejecución `query::Q`** — filtros seguros en tiempo de compilación. `User::objects().where_(Q!(User.email__icontains = "alice"))` no compila si el nombre del campo tiene una errata. Variante componible en tiempo de ejecución para chips de filtro del admin: `let q = rustango::query::Q::eq("active", true) & rustango::query::Q::gt("age", 18i64);`.
- **`.distinct_on(&["author"])`** — nativo en PG; fallback portable con funciones de ventana en MySQL / SQLite. Patrones de "el más reciente por grupo".
- **`bulk_upsert(rows, unique_fields, update_fields, &pool)`** — inserta muchas filas en una sentencia, o las actualiza si hay conflicto. `ON CONFLICT` / `ON DUPLICATE KEY UPDATE` tri-dialecto. Si una clave se repite, gana la última fila.
- **`explain_pool()`** — `EXPLAIN` tri-dialecto. PG `EXPLAIN (FORMAT JSON, ANALYZE, BUFFERS)` / MySQL `EXPLAIN ANALYZE` / SQLite `EXPLAIN QUERY PLAN`.
- **Biblioteca de funciones de BD** — `Cast`, `LPad`, `RPad`, `MD5`, `SHA1`, `SHA256`, `Position`, `Repeat`, `Reverse`, `Sign`, `Mod`, `Power`, `Sqrt`. Emisión por dialecto con errores claros donde SQLite carece de la función.
- **Tipos de campo** — `rust_decimal::Decimal` (nativo en PG/MySQL, en SQLite vía shim de Decode), `chrono::NaiveTime`, `Vec<u8>` (`FieldType::Binary`) ahora aceptados por `#[derive(Model)]` (v0.42).
- **`ModelForm::prepare_save()` / `PreparedSave`** (v0.42) — valida sin escribir de inmediato. Valida ahora, muta el conjunto de escritura preparado, confirma cuando estés listo.
- **`#[rustango(unique_when(columns = "...", condition = "..."))]`** — restricciones únicas parciales. "Email único por fila no eliminada" / "Slug único por tenant".
- **`manage dbmigrate make --merge`** — un archivo de fusión sobre dos hojas del grafo de migraciones. Ver [Motor de migraciones v2](migrations-v2.md#flags).

El CHANGELOG contiene el índice completo de tickets de cada versión.

## Tabla de contenidos

- [Variantes estricta y flexible](#variantes-estricta-y-flexible)
- [Consultas](#consultas)
- [Valores calculados y funciones de base de datos](#valores-calculados-y-funciones-de-base-de-datos)
- [Agregaciones](#agregaciones)
- [Joins y precarga de filas relacionadas](#joins-y-precarga-de-filas-relacionadas)
- [Operaciones en lote](#operaciones-en-lote)
- [Insertar o actualizar (upsert)](#insertar-o-actualizar-upsert)
- [Transacciones](#transacciones)
- [Muchos-a-muchos](#muchos-a-muchos)
- [JSON / JSONB](#json--jsonb)
- [Borrado lógico (soft delete)](#borrado-lógico-soft-delete)
- [Rastro de auditoría](#rastro-de-auditoría)
- [Válvula de escape a SQL crudo](#válvula-de-escape-a-sql-crudo)
- [Carga perezosa de FK](#carga-perezosa-de-fk)
- [Cuatro maneras de filtrar](#cuatro-maneras-de-filtrar)
- [Consultas acotadas por tenant](#consultas-acotadas-por-tenant)
- [Señales](#señales)
- [Consejos de rendimiento](#consejos-de-rendimiento)

---

## Variantes estricta y flexible

El ORM tiene dos variantes, y ambas siguen soportadas.

- **Estricta** — constantes de columna tipadas como `Post::status`. El compilador verifica el campo, el tipo del valor y el modelo. Úsala en el código de aplicación; esta guía la muestra primero.
- **Flexible** — nombres de campo como strings, como `"status"`. Se verifican cuando el queryset compila (`.compile()` o el primer fetch) y fallan con `QueryError::UnknownField`. Úsala donde el campo solo se conoce en tiempo de ejecución: admin, CRUD genérico, filtros y ordenamientos que vienen de una petición.

| Tarea | Estricta (verificada al compilar) | Flexible (verificada en `.compile()`) |
|---|---|---|
| Filtrar | `.where_(Post::status.eq("draft"))` | `.filter("status", "draft")` |
| Actualizar | `.set_typed(Post::status.set("archived"))` | `.set("status", "archived")` |
| Actualizar desde columnas | `.set_typed(Post::views.set_expr(Post::views.f() + 1))` | `.set_expr("views", F("views") + 1)` |
| Comparar columnas | `Post::views.gt_expr(Post::likes.f() * 2)` | `Post::views.gt_expr(F("likes") * 2)` |
| Ordenar | `.order_by(Post::published_at.desc().nulls_last())` | `.order_by(&[("published_at", true)])` |
| Ordenar por expresión | `.order_by_expr(Post::a.f() + Post::b.f(), true)` | `.order_by_expr(F("a") + F("b"), true)` |
| Relaciones | `.select_related(Post::author)`, `fetch_with_prefetch(qs, Post::author, &pool)` | `.select_related("author")`, `fetch_with_prefetch(qs, "author", &pool)` |
| Agregados | `sum(Post::views)`, `.group_by(Post::author)`, `.sum::<i64>(Post::views, &pool)` | `sum("views")`, `.group_by("author")`, `.sum::<i64>("views", &pool)` |
| Ventanas | `.partition_by(Post::author).order_by(Post::views.desc())` | `.partition_by("author").order_by(&[("views", true)])` |

Una llamada estricta solo acepta columnas de su propio modelo: `Post::objects().order_by(Author::name.asc())` y `Post::views.set_expr(Author::id.f())` no compilan, y `select_related` solo acepta una columna `ForeignKey`. `F("col")` nombra la columna SQL y se mezcla en una expresión estricta. La verificación del modelo termina en los builders que toman un `Expr` simple (`funcs::lower`, `case()`) y en los builders de agregados y ventanas, que verifican la columna pero no el modelo.

Solo flexible: `values(...)`, `values_dict` / `only` / `defer`, `distinct_on`, lookups `"author__name"` a través de relaciones, y la precarga de una relación muchos-a-muchos o inversa por nombre.

## Consultas

`use rustango::prelude::*;` trae de una vez los traits de extensión del ORM (`FetcherPool`, `CounterPool`, `ExistsPool`, `UpdaterPool`, `FetcherTx`), los traits de atajos de modelo (`ModelShortcuts`, `PkShortcuts`, `SoftDeleteShortcuts`: `Post::find`, `Post::count`, `post.refresh_from_db` …), `Column`, `Model` y `Auto`. Sin ellos, `.count(&pool)` o `.fetch(&pool)` falla con "QuerySet is not an iterator", y `Post::find(..)` con "no function or associated item named `find`". Los ejemplos de abajo importan cada trait por su nombre.

Lee filas de la base de datos. `Post::objects()` inicia una consulta; encadenas filtros y ordenamiento, luego llamas a `.fetch(&pool).await?` para ejecutarla y recuperar un `Vec<Post>`. `.where_(...)` añade una condición unida con AND.

```rust
use rustango::core::Column as _;
use rustango::core::{Op, SqlValue, WhereExpr};   // for filter_op / where_raw below
use rustango::sql::FetcherPool as _;

// Simplest — fetch all
let posts = Post::objects().fetch(&pool).await?;

// Single equality filter
let drafts = Post::objects()
    .where_(Post::status.eq("draft"))
    .fetch(&pool).await?;

// Chained filters (AND)
let recent_drafts = Post::objects()
    .where_(Post::status.eq("draft"))
    .where_(Post::author_id.eq(42))
    .where_(Post::deleted_at.is_null())
    .order_by(Post::created_at.desc())
    .limit(20)
    .fetch(&pool).await?;

// String-keyed filter (validated at compile of the queryset)
let by_id = Post::objects()
    .filter_op("id", Op::Eq, SqlValue::I64(42))
    .fetch(&pool).await?;

// OR / nested
let qs = Post::objects().where_raw(WhereExpr::Or(vec![
    Post::status.eq("draft").into(),
    Post::status.eq("review").into(),
]));

// XOR. Matches rows where an odd number
// of operands evaluate to true (binary case = "exactly one is true").
let either_but_not_both = Post::objects()
    .where_(Post::status.eq("draft").xor(Post::author_id.eq(42)))
    .fetch(&pool).await?;
// Tri-dialect emission: native logical XOR exists on MySQL but not PG
// or SQLite, so the writer emits a portable CASE-WHEN-1/0 tally
// `% 2 = 1`; a NULL operand counts as false.
```

### Filtros de comparación

Los métodos de filtro cotidianos, uno por cada operador SQL. Estos son los field lookups (`__gt`, `__in`, `__icontains`, etc.) en forma tipada.

```rust
Post::objects().where_(Post::view_count.gt(100)).fetch(&pool).await?;
Post::objects().where_(Post::view_count.gte(100)).fetch(&pool).await?;
Post::objects().where_(Post::view_count.lt(100)).fetch(&pool).await?;
Post::objects().where_(Post::view_count.lte(100)).fetch(&pool).await?;
Post::objects().where_(Post::status.ne("archived")).fetch(&pool).await?;
Post::objects().where_(Post::id.is_in([1, 2, 3])).fetch(&pool).await?;
Post::objects().where_(Post::status.not_in(["draft", "deleted"])).fetch(&pool).await?;
Post::objects().where_(Post::title.like("%draft%")).fetch(&pool).await?;          // case-sensitive contains
Post::objects().where_(Post::title.ilike("%draft%")).fetch(&pool).await?;         // case-insensitive contains
Post::objects().where_(Post::title.ilike("Hello%")).fetch(&pool).await?;          // case-insensitive starts-with
Post::objects().where_(Post::deleted_at.is_null()).fetch(&pool).await?;
Post::objects().where_(Post::published_at.between(start, end)).fetch(&pool).await?;
```

En un campo enum (`text_enum`, ver [modelos](models.md#campos-enum-guardados-como-texto))
un filtro toma el enum, no una cadena: `Post::stage.eq(Stage::Live)`,
`Post::stage.is_in([Stage::Draft, Stage::Live])`. Vincula el nombre guardado.
`pluck::<Stage>("stage")` también lee el enum.

### Ordenar resultados

Ordena filas por una o más columnas, por una expresión, o con control explícito sobre dónde caen los NULL. `Post::col.asc()` / `.desc()` dan una clave tipada; `.order_by` toma una, un array de ellas o la forma flexible `&[("col", desc)]`:

```rust
use rustango::core::funcs::lower;
use rustango::core::{F, NullsOrder};

// 1. Plain field + ASC/DESC — implicit NULLS handling differs between
//    dialects; see the dialect note below.
Post::objects()
    .order_by([Post::published_at.desc(), Post::id.asc()])
    .fetch(&pool).await?;
// Relaxed: the same by name, checked at `.compile()`.
Post::objects()
    .order_by(&[("published_at", true), ("id", false)])
    .fetch(&pool).await?;

// 2. Explicit NULLS FIRST/LAST control — portable across PG, MySQL,
//    and SQLite. MySQL has no native `NULLS …` keyword; the writer
//    emulates with an `<col> IS NULL` pre-sort term so the on-wire
//    ordering matches PG/SQLite.
Post::objects()
    .order_by(Post::score.desc().nulls_last())
    .fetch(&pool).await?;
Post::objects()
    .order_by_with_nulls(&[("score", true, NullsOrder::Last)])
    .fetch(&pool).await?;

// 3. Any expression in the ORDER BY position — case-insensitive
//    title sort via `LOWER(title)`, computed sort keys via
//    `case() / when() / value()`, arithmetic over columns.
Post::objects()
    .order_by_expr(lower(Post::title.f()), false)
    .order_by_expr_with_nulls(Post::score.f() + 1_i64, true, NullsOrder::Last)
    .fetch(&pool).await?;
// Relaxed: `F("col")` names the column instead.
Post::objects()
    .order_by_expr(lower(F("title")), false)
    .fetch(&pool).await?;
```

**Manejo de NULL por dialecto (sin `NullsOrder` explícito establecido):**

| Dialecto | Predeterminado ASC | Predeterminado DESC |
|---|---|---|
| PostgreSQL | NULLS LAST | NULLS FIRST |
| SQLite | NULLS LAST | NULLS FIRST |
| MySQL | NULLs primero (semántica de valor-más-pequeño) | NULLs al final |

Usa `.nulls_first()` / `.nulls_last()` en una clave tipada, o `.order_by_with_nulls(...)` / `.order_by_expr_with_nulls(...)`, para fijar la ubicación; de lo contrario se aplica el valor predeterminado nativo de la base de datos. En MySQL el writer emite `<col> IS NULL <asc|desc>` por delante del ordenamiento real para emular; el SQL emitido tiene dos términos ORDER BY por columna fijada, pero la semántica coincide con PG/SQLite.

**Composición de la cadena.** `.order_by(...)`, `.order_by_with_nulls(...)` y `.order_by_expr(...)` se acumulan en una lista unificada en **orden de registro**. `.reorder(...)` toma las mismas claves y limpia toda llamada de order-by previa. `.flip_order_by()` invierte cada dirección Y también intercambia `NullsOrder::First` ↔ `NullsOrder::Last` para que la semántica de "NULLs en el mismo extremo" sobreviva a una inversión (para `First` / `Last` explícitos; el comportamiento predeterminado del dialecto bajo `Default` sigue rastreando la dirección).

### Nombres de campo y de columna

Una columna tipada (`Post::author`) no necesita ninguno de los dos nombres. En la forma flexible, `filter`, `exclude`, `order_by`, `distinct_on`, `aggregate().group_by`, `aggregate().order_by` y el `partition_by` / `order_by` de una ventana toman el nombre del campo Rust: `author` para `#[rustango(column = "author_id")] author: ForeignKey<Author>`. `distinct_on`, `group_by` y las claves de ventana también toman el nombre de columna, como antes. Un nombre desconocido es `QueryError::UnknownField` en `compile()`. `aggregate().order_by` también acepta un alias de anotación o un `alias.col` unido.

### Ordenamiento aleatorio

Devuelve las filas en orden aleatorio. Usa `.order_random()`. Emite `ORDER BY RANDOM()` en PG y SQLite, `ORDER BY RAND()` en MySQL. Práctico para rotación de banners, muestreo o asignación de buckets de tests A/B sin traer las filas a la aplicación para barajarlas.

```rust
// Three random posts.
Post::objects()
    .order_random()
    .limit(3)
    .fetch(&pool).await?;

// Random tie-breaker after a primary sort: posts ordered by score
// descending, with ties shuffled.
Post::objects()
    .order_by(&[("score", true)])
    .order_random()
    .fetch(&pool).await?;
```

La variante de IR no lleva dirección ni cláusula NULLS: el ordenamiento aleatorio es no-ordenado por definición, y la clave aleatoria se calcula por fila (no-NULL).

**Advertencia de rendimiento.** `ORDER BY RANDOM()` fuerza un **escaneo completo de tabla + ordenamiento en memoria por una clave aleatoria por fila**. El planificador de consultas no puede usar un índice. Para tablas mucho más grandes que la memoria, prefiere el patrón amigable con los índices:

```rust
// Coin-flip offset; range-scans the PK index.
let max_id: i64 = Post::objects().max::<i64>("id", &pool).await?.unwrap_or(0);
let offset = rand::random::<u32>() as i64 % max_id.max(1);
Post::objects()
    .where_(Post::id.gte(offset))
    .order_by(&[("id", false)])
    .limit(1)
    .fetch(&pool).await?;
```

La contrapartida: la adyacencia en las filas del resultado refleja la adyacencia de la PK, así que no es "uniformemente aleatorio" en sentido estricto — pero está libre del costo del escaneo completo de tabla.

### Paginación

Trae una página de resultados a la vez. `.limit(size).offset(...)` es la forma simple por número de página; la forma con cursor ("todo lo que sigue al último id que vi") escala mejor en tablas grandes.

```rust
// Page-number — page 2 of 50-row pages = LIMIT 50 OFFSET 50.
let page = Post::objects().limit(50).offset(50).fetch(&pool).await?;

// Cursor (manual — no auto-next-token from QuerySet)
let next = Post::objects()
    .where_(Post::id.gt(last_id))
    .order_by(&[("id", false)])
    .limit(50)
    .fetch(&pool).await?;
```

Para paginación con cursor del lado HTTP, usa `ViewSet::cursor_pagination("id")` en su lugar.

### Traer filas a un mapa

Busca muchas filas por una lista de valores y recupéralas como un `HashMap` indexado por esa columna. Usa `.in_bulk(...)` para "trae estas N filas en un solo viaje de ida y vuelta, indexadas por id". Un `HashMap<K, V>` es el diccionario / tabla hash de Rust.

```rust
use std::collections::HashMap;
use rustango::sql::Auto;

// Default shape: keyed by the Auto<i64> PK.
let books: HashMap<i64, Book> = Book::objects()
    .in_bulk(Book::id, [1_i64, 2, 3], |b| match b.id {
        Auto::Set(v) => v,
        Auto::Unset  => unreachable!("fetched row has Auto::Set PK"),
    }, &pool)
    .await?;
assert_eq!(books[&1].title, "The Rust Programming Language");

// `field_name=` equivalent — key by any unique column.
let by_isbn: HashMap<String, Book> = Book::objects()
    .in_bulk(Book::isbn, ["isbn-1".to_string()], |b| b.isbn.clone(), &pool)
    .await?;
```

Se compone con filtros `.where_()` previos — la lista `IN` se une con AND al WHERE existente. Un `ids` vacío hace un corto-circuito con un mapa vacío (no se emite SQL). El closure maneja el desempaquetado de `Auto<T>` / `ForeignKey<T, K>` explícitamente, dando a quien llama control sobre cómo se materializa la clave.

Hermano acotado por tenant: `in_bulk_on(column, ids, extract, &executor)` acepta cualquier `SqlExecutor` — combínalo con `tenant.conn().await?` para tenants en modo schema.

Una sentencia admite como máximo 65535 binds (32766 en SQLite). `in_bulk`, `find_many`, `destroy` y los prefetch que reciben un pool reparten una lista larga de claves en varias sentencias. Cuando una lista no se puede dividir, la llamada devuelve `ExecError::InListUnsplittable { table, keys, max }`, donde `max` son los binds que quedan. Ocurre con una lista `IN` de un filtro de `QuerySet` que pasa del tope, con un prefetch o `in_bulk` cuyo límite u offset se aplicaría por lote, y con `in_bulk_on` con más claves de las que caben en una lista, ya que un executor ejecuta una sola sentencia. La sentencia no se envía. Ejecútala sobre un pool, o envía menos claves.

### Bloquear filas para actualización

Bloquea las filas que seleccionas para que ninguna otra transacción pueda cambiarlas hasta que confirmes — la forma estándar de reclamar trabajo o prevenir actualizaciones perdidas. Llama a `.select_for_update()`; añade `SELECT … FOR UPDATE` (o una variante) y el bloqueo dura mientras dure la transacción circundante.

```rust
// Canonical "claim next available row" pattern. Worker A grabs the
// lowest-priority pending job; concurrent worker B with SKIP LOCKED
// skips A's row and grabs the next instead — no blocking.
let mut tx = rustango::sql::write_transaction(&pool).await?;
let claim: Vec<Job> = Job::objects()
    .where_(Job::status.eq("pending"))
    .order_by(&[("priority", false)])
    .limit(1)
    .select_for_update()
    .skip_locked()
    .fetch_on(&mut tx).await?;
// ... mark claim[0] as in-progress, do work ...
tx.commit().await?;
```

**Métodos del builder** — encadena para optar por ellos:

- `.select_for_update()` — `FOR UPDATE` simple.
- `.skip_locked()` — añade `SKIP LOCKED`; las filas retenidas por otra tx se filtran silenciosamente en lugar de bloquear.
- `.nowait()` — añade `NOWAIT`; expone un error del driver de inmediato si cualquier fila coincidente está bloqueada. Mutuamente excluyente con `skip_locked` (el writer elige el más permisivo `SKIP LOCKED` si ambos están establecidos).
- `.no_key()` — emite `FOR NO KEY UPDATE` en su lugar (PG 9.3+). Bloqueo más débil que no bloquea a escritores que tocan solo columnas que no son clave.
- `.of(&["table_or_alias", …])` — restringe el bloqueo a tablas específicas cuando la consulta hace JOIN.

Llamar a `.skip_locked()` / `.nowait()` / `.no_key()` / `.of(…)` sin un `.select_for_update()` previo habilita el bloqueo implícitamente, para que la llamada quede lo más corta posible.

**Comportamiento tri-dialecto:**

| Dialecto | Comportamiento |
|---|---|
| PostgreSQL | Soporte completo — cada flag emite su sintaxis nativa. |
| MySQL 8.0.1+ | Soporta todo excepto `NO KEY` — ese flag recae en `FOR UPDATE` simple (el bloqueo más estricto). |
| SQLite | Sin sintaxis de bloqueo a nivel de fila; el writer no emite ninguna cláusula. Abre la transacción con `rustango::sql::write_transaction(&pool)`: toma el bloqueo de escritura de la base de datos en el `BEGIN`, así que un segundo worker espera y luego ve la fila reclamada. Una de `transaction_pool` no bloquea nada hasta que escribe, y el segundo escritor falla con `SQLITE_BUSY`. Un bloque `atomic` hace lo mismo: su bloque SQLite más externo empieza con `BEGIN IMMEDIATE`. |

**Debe ejecutarse dentro de una transacción.** `FOR UPDATE` fuera de una tx es un no-op en PostgreSQL (la tx implícita de una sola sentencia libera el bloqueo de inmediato) y un error en MySQL. Ábrela con `rustango::sql::write_transaction(&pool)` y lee con `.fetch_on(&mut tx)`; funciona en todos los backends.

### Combinar consultas (unión, intersección, diferencia)

Fusiona dos o más consultas sobre el mismo modelo con operadores de conjunto de SQL: `.union()`, `.intersection()` y `.difference()`.

```rust
// Posts that are EITHER drafts OR currently in review.
let inbox: Vec<Post> = Post::objects()
    .where_(Post::status.eq("draft"))
    .union(Post::objects().where_(Post::status.eq("review")))
    .order_by(&[("created_at", true)])
    .limit(50)
    .fetch(&pool).await?;
```

**Métodos del builder**:

| Método | SQL | Semántica |
|---|---|---|
| `.union(other)` | `UNION` | Combinar + deduplicar |
| `.union_all(other)` | `UNION ALL` | Combinar, conservar duplicados (más barato, sin pasada DISTINCT) |
| `.intersection(other)` | `INTERSECT` | Filas en AMBOS querysets |
| `.difference(other)` | `EXCEPT` | Filas en el primer queryset pero NO en los otros |

Cada método toma un `QuerySet<T>` — ambas ramas deben apuntar al mismo modelo `T`, así que la forma de columnas coincide por construcción (verificado en tiempo de compilación por los genéricos de Rust). Las llamadas se acumulan; mezclar operadores en una sola cadena está permitido (`a.union(b).intersection(c)` se evalúa de izquierda a derecha en todos los backends, como `(a ∪ b) ∩ c`).

**Los modificadores externos se aplican al resultado fusionado**:

```rust
// Outer .order_by() / .limit() / .offset() / .select_for_update()
// set AFTER the union apply to the combined resultset, NOT per-branch.
let page: Vec<Post> = qs_a
    .union(qs_b)
    .union(qs_c)
    .order_by(&[("id", false)])    // sorts the merged rows
    .limit(20)                     // caps the merged count
    .offset(40)                    // skips into the merged result
    .fetch(&pool).await?;

// Per-branch ORDER BY / LIMIT stay INSIDE the branch's parens:
let mixed = qs_a
    .union(qs_b.order_by(&[("id", true)]).limit(5))   // branch picks its top 5
    .fetch(&pool).await?;
```

**Tri-dialecto**: PostgreSQL + SQLite soportan los cuatro operadores en todas las versiones que **Rustango** soporta. MySQL 8.0+ soporta `UNION`/`UNION ALL`; `INTERSECT`/`EXCEPT` llegaron en MySQL 8.0.31. Las versiones más antiguas de MySQL exponen el error de sintaxis del driver en el momento del fetch — no hay un gate del lado del cliente.

**Camino de error en el builder tipado**: `.union(other_qs)` (y `.intersection()` / `.difference()`) compila la rama de forma anticipada y hace panic si la rama no compila (columna con errata, etc.). Para composición falible donde quien llama quiere un `Result`, compila la rama primero y pásala vía `.with_compound(SetOp::Union, branch)` — un único punto de entrada genérico cubre todos los operadores. El panic es deliberado: una rama incorrecta es un error de programador, no una condición de datos en tiempo de ejecución.

### Streaming de conjuntos de resultados grandes

Procesa una tabla enorme sin cargarla toda en memoria. Llama a `.iterator(chunk_size)`; trae `chunk_size` filas a la vez (vía `LIMIT N OFFSET M`) y nunca almacena en búfer el conjunto de resultados completo. Recurre a ella en exportaciones de millones de filas, pipelines de ETL y trabajos por lotes.

```rust
// 1. Whole-chunk loop — process N rows at a time.
let mut iter = Post::objects()
    .where_(Post::published.eq(true))
    .order_by(&[("id", false)])
    .iterator(2_000)?;
while let Some(chunk) = iter.next_chunk(&pool).await? {
    for post in chunk { /* … */ }
}

// 2. Row-by-row loop — buffer one chunk internally, yield one row.
let mut iter = Post::objects().order_by(&[("id", false)]).iterator(2_000)?;
while let Some(post) = iter.next_row(&pool).await? {
    /* … */
}
```

**Establece un `order_by`.** `OFFSET` contra una consulta sin un ordenamiento estable devuelve filas impredecibles entre chunks — típicamente `.order_by(&[("pk", false)])` para que cada chunk se recoja limpiamente. El método no impone el ordenamiento (algunas consultas legítimamente no quieren ordenamiento, p. ej. un vaciado de un solo tiro), pero iterar sin ordenar es un peligro latente.

**Contrapartida frente a los cursores del lado del servidor.** Esto es un simple fragmentador con LIMIT/OFFSET. Sobre una columna de ordenamiento indexada con btree, PostgreSQL escanea las primeras N filas antes de devolver la (N+1)-ésima — así que la paginación profunda es un trabajo total de `O(n²)`. Para un vaciado de 10M filas esto importa; para 100k filas normalmente no. El fragmentador gana en portabilidad (funciona en todos los backends sin sobrecarga de transacciones) y simplicidad (sin gestión del ciclo de vida del cursor). Para lecturas verdaderamente en streaming en PG, baja a sqlx crudo sobre una conexión retenida (`pool.acquire()`, luego `sqlx::query(...).fetch(...)` en la rama Postgres de `conn.conn()`) — el protocolo extendido hace streaming desde el servidor sin re-búsqueda por offset.

**Mezclar `next_chunk` y `next_row` en el mismo iterador es seguro.** El búfer interno `VecDeque` se drena en orden de fila antes de cualquier nuevo fetch de BD, así que `next_chunk` tras un vaciado parcial de `next_row` produce primero las filas restantes en búfer, y luego continúa con chunks nuevos.

Tanto `.rows_seen()` (conteo acumulado) como `.is_exhausted()` (bandera post-vaciado) están disponibles para reportar progreso y para comprobaciones de terminación.

**Peligro de escritura concurrente.** Cada chunk es una consulta separada, así que las filas insertadas/eliminadas entre chunks pueden omitirse o duplicarse (el clásico problema de "ventanas" de la paginación con OFFSET). Para tablas de solo-lectura / solo-append — el caso de uso típico de exportación — esto no es una preocupación. Para tablas que se escriben de forma concurrente, ejecuta el bucle dentro de un bloque `atomic` sobre el mismo pool: cada chunk corre entonces en la transacción del bloque y pagina por clave primaria (ver abajo). Con un handle de `transaction_pool`, que `ChunkedIter` no acepta, haz a mano el SELECT fragmentado contra la tx:

```rust
let mut tx = rustango::sql::transaction_pool(&pool).await?;
rustango::sql::raw_execute_tx("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ", vec![], &mut tx)
    .await?;

// Hand-loop LIMIT/OFFSET chunks against the tx with `.fetch_on(&mut tx)`,
// so every chunk reads from the same snapshot.
let chunk_size = 2_000_i64;
let mut offset = 0_i64;
loop {
    let rows: Vec<Post> = Post::objects()
        .order_by(&[("id", false)])
        .limit(chunk_size)
        .offset(offset)
        .fetch_on(&mut tx)
        .await?;
    if rows.is_empty() { break; }
    for post in &rows { /* … */ }
    if (rows.len() as i64) < chunk_size { break; }
    offset += rows.len() as i64;
}
tx.commit().await?;
```

**Dentro de un bloque `atomic`.** Con el pool del bloque, cada chunk corre en la transacción del bloque: ve las escrituras del bloque, conserva los bloqueos de fila de `.select_for_update()` hasta el commit y pagina por clave primaria (`WHERE pk > last`) en lugar de `OFFSET`, así que las filas que el bucle saca del filtro no se saltan. El queryset debe estar ordenado por la clave primaria (en cualquier sentido) o no estar ordenado, seleccionar la clave primaria y no ser una operación de conjuntos; si no, `next_chunk` devuelve `ExecError::InAtomic`. Consulta [Transacciones](transactions.md#iterar-en-un-bloque).

**Fuera de un bloque, `select_for_update()` no se propaga entre chunks.** Los bloqueos de fila se liberan al final de la transacción implícita de cada chunk. Para un vaciado con bloqueo sobre un handle de `transaction_pool` tienes dos caminos, cada uno con una contrapartida:

- **`.fetch_on(&mut tx)` de todo el resultado** — un solo viaje de ida y vuelta, el `Vec<T>` completo en memoria. Está bien cuando el resultado cabe.
- **LIMIT/OFFSET a mano dentro de la tx** — la misma forma que el fragmento de aislamiento de snapshot de arriba; los chunks se mantienen en streaming pero estás fuera de la API `ChunkedIter`.

**`chunk_size` debe ser > 0.** Los valores cero o negativos hacen panic. Elige un valor que quepa en tu presupuesto de tamaño de fila (`2000` es un buen punto de partida para filas estrechas; más bajo para columnas anchas TEXT/JSONB).

### Seleccionar columnas específicas

Trae solo unas pocas columnas en lugar de structs `Post` completos, con `.values(...)` y `.values_list(...)`. Úsalos cuando solo necesitas un par de columnas de una tabla ancha, o cuando el resultado alimenta código dinámico (plantillas, exportación a CSV, JSON). Recuperas mapas, tuplas o una lista tipada plana en lugar de instancias del modelo.

```rust
use rustango::core::SqlValue;
use std::collections::HashMap;

// 1. Column-keyed map per row.
let rows: Vec<HashMap<String, SqlValue>> = Post::objects()
    .where_(Post::published.eq(true))
    .order_by(&[("id", false)])
    .values_dict(&["id", "title"])
    .fetch(&pool).await?;

// 2. Ordered tuple per row.
//    Cell ordering matches the column-list argument.
let rows: Vec<Vec<SqlValue>> = Post::objects()
    .values_list(&["title", "id"])  // title first, id second
    .fetch(&pool).await?;

// 3. Single-column typed scalar.
//    Returns Vec<U> directly via sqlx's typed scalar path.
let ids: Vec<i64> = Post::objects()
    .where_(Post::published.eq(true))
    .values_list_flat("id")
    .fetch::<i64>(&pool).await?;
```

**Tres builders, un IR.** Los tres establecen `SelectQuery::projection` a la lista de columnas validada — el SQL es idéntico entre las tres formas terminales; solo difiere la decodificación de fila:

| Builder | Forma SQL | Devuelve |
|---|---|---|
| `.values_dict(&[cols])` | `SELECT col1, col2 FROM …` | `Vec<HashMap<String, SqlValue>>` |
| `.values_list(&[cols])` | `SELECT col1, col2 FROM …` | `Vec<Vec<SqlValue>>` (ordenado por `cols`) |
| `.values_list_flat(col)` | `SELECT col FROM …` | `Vec<U>` (tipado, vía `fetch::<U>(...)`) |

**Funciona con el resto de la cadena de consulta.** `.where_()`, `.filter()`, `.order_by()`, `.limit()`, `.offset()` y los operadores de conjunto (`.union()` / `.intersection()` / `.difference()`) — cada método llamado ANTES de `.values_*` se propaga. Los builders de values son terminales (nada se encadena después de ellos), así que establece la forma de la consulta primero y luego trae. Una operación de conjunto ordenada por una columna fuera de la proyección también compara esa columna y luego la quita de las filas.

**Validación en el momento de `.compile()` / `.fetch()`:**
- Lista de columnas vacía (`.values_dict(&[])`) → [`QueryError::EmptyValuesProjection`].
- Nombre de columna con errata (`.values_dict(&["nope"])`) → [`QueryError::UnknownField`].

**Tri-dialecto: emisión de proyección idéntica entre PG / MySQL / SQLite** (solo difiere el entrecomillado de identificadores). Para `.values_list_flat::<U>(...)`, `U` debe implementar `Decode + Type` de sqlx en cada backend que el binario tenga como objetivo — las opciones comunes (`i64`, `i32`, `String`, `bool`, `f64`) funcionan universalmente.

**¿Por qué no cambiar el `.values()` existente para hacer proyección pura?** `QuerySet::values(cols)` ya asciende a [`AggregateBuilder`] para el camino de auto-inferencia de GROUP BY. Renombrarlo rompería ~20 sitios de llamada existentes. Los nuevos métodos de cadena `.values_dict()` / `.values_list()` / `.values_list_flat()` conviven junto a él, dejando el camino de agregación intacto. El error preexistente `QueryError::ValuesRequiresAggregate` sigue disparándose para `.values(cols).compile()` sin un `.annotate(...)` posterior — su mensaje ahora dirige a quien llama hacia los nuevos métodos de proyección pura.

### Incluir o excluir columnas

Misma idea que la sección anterior, pero como par incluir/excluir: `.only("id", "name")` conserva solo las columnas nombradas, `.defer("big_field")` conserva todo excepto esas. Úsalos en tablas anchas donde columnas grandes TEXT / BLOB / JSONB hacen que las vistas de lista sean caras de leer:

```rust
// .only(...) — fetch only the named columns.
let rows: Vec<HashMap<String, SqlValue>> = Post::objects()
    .where_(Post::published.eq(true))
    .only(&["id", "title"])
    .fetch(&pool).await?;

// .defer(...) — fetch everything except the named columns.
// Useful for "list view: skip body / metadata / large JSON".
let rows: Vec<HashMap<String, SqlValue>> = Post::objects()
    .defer(&["body", "raw_html"])
    .fetch(&pool).await?;
```

**Semántica**: `.only(&[cols])` es un sinónimo de `.values_dict(cols)` — mismo IR, misma forma de retorno, punto de entrada separado por legibilidad. `.defer(&[cols])` calcula el complemento contra el schema del modelo (cada columna escalar del modelo EXCEPTO las listadas) y encamina al mismo camino.

**Salvedad — el retorno no es un `Model`.** No existen instancias de modelo parcialmente hidratadas que carguen los campos que faltan al acceder al atributo; la forma de retorno es `Vec<HashMap<String, SqlValue>>` (o `Vec<Vec<SqlValue>>` si intercambias por `.values_list(...)` en su lugar). La decodificación tipada de fila parcial está en cola para una futura entrega.

**Seguridad ante erratas**: `.defer(&["nope_col"])` expone `QueryError::UnknownField` en el momento de `.compile()` — la errata no se convierte silenciosamente en "proyecta todas las columnas". `.only(&[])` expone `QueryError::EmptyValuesProjection`; `.defer(&[])` es un no-op semántico (proyecta todas las columnas).

### Coincidencia con expresiones regulares

Compara una columna contra un patrón regex, con los lookups `__regex` / `__iregex`. `.regex()` distingue mayúsculas/minúsculas, `.iregex()` no las distingue, y `.not_regex()` / `.not_iregex()` son las formas negadas.

```rust
use rustango::core::Column as _;

// Names starting with "al" (case-sensitive).
User::objects()
    .where_(User::name.regex("^al.*"))
    .fetch(&pool).await?;

// Names starting with "al" — case-insensitive.
User::objects()
    .where_(User::name.iregex("^al.*"))
    .fetch(&pool).await?;

// Negated: exclude names starting with "admin" (case-sensitive).
User::objects()
    .where_(User::name.not_regex("^admin"))
    .fetch(&pool).await?;

// Lookup-suffix string form.
User::objects()
    .filter("name__iregex", "^bob")
    .fetch(&pool).await?;
```

**Emisión tri-dialecto**:

| Dialecto | Sensible a mayúsculas | Insensible a mayúsculas | Notas |
|---|---|---|---|
| PostgreSQL | `<col> ~ ?` / `<col> !~ ?` | `<col> ~* ?` / `<col> !~* ?` | Operadores POSIX nativos |
| MySQL | `` `col` REGEXP CONCAT('(?-i)', ?) `` / `NOT REGEXP` | `` `col` REGEXP CONCAT('(?i)', ?) `` / `NOT REGEXP` | Flag inline (ICU/PCRE), sea cual sea la collation |
| SQLite | `"col" REGEXP ?` / `"col" NOT REGEXP ?` | `"col" REGEXP ('(?i)' \|\| ?)` / `NOT REGEXP` | Necesita la función de usuario `regexp` cargada en la conexión |

**SQLite requiere una función de usuario `regexp` registrada** — no está incorporada. sqlx-sqlite 0.8 **no** registra una por defecto. Dos caminos para habilitarla:

1. **Fácil** — habilita la característica cargo `regexp` de sqlx-sqlite, luego opta por ella en la conexión:
   ```rust
   use sqlx::sqlite::SqliteConnectOptions;
   let opts = SqliteConnectOptions::new()
       .filename("app.db")
       .with_regexp();  // gated on sqlx-sqlite/regexp
   ```
2. **Manual** — registra un closure de Rust vía `SqliteConnection::lock_handle()` + FFI cruda (`sqlite3_create_function_v2`).

Sin una, la consulta emite SQL `REGEXP` válido que SQLite rechaza en ejecución con `no such function: regexp` (limpio para el parser — `tests/regex_sqlite_live.rs` fija esto).

**El dialecto de patrón difiere entre backends.** PostgreSQL usa regex extendida POSIX; MySQL usa regex basada en ICU con su propio sabor; SQLite delega a lo que sea que implemente la función de usuario (típicamente el crate `regex` de Rust). Los patrones que se apoyan en sintaxis específica del dialecto (p. ej. los límites de palabra `\m` / `\M` de PG) no son intercambiables — mantente en el subconjunto portable (`^`, `$`, `.`, `*`, `+`, `?`, `[...]`, `()`, `|`) si el mismo modelo se consulta desde múltiples backends.

**Los valores no-string se rechazan en `.compile()`** — pasar `SqlValue::I64(42)` a `__regex` expone `QueryError::InvalidLookupValue { suffix: "regex", expected: "SqlValue::String(<regex pattern>)", … }` en lugar de convertir silenciosamente.

---

## Valores calculados y funciones de base de datos

Deja que la base de datos calcule cosas en lugar de traer filas a la aplicación, mutarlas y escribirlas de vuelta. `F("col")` se refiere a una columna por nombre, y los builders `funcs::*` envuelven funciones SQL escalares como `LOWER` o `COALESCE`. Juntos desbloquean tres patrones que el `.set()` / `.where_()` basado en valores simples no puede expresar:

### Incrementos atómicos (sin carrera de leer-modificar-escribir)

El clásico bug del contador — traer una fila, incrementar un campo, guardar — pierde actualizaciones cuando dos peticiones se ejecutan a la vez. `Post::view_count.f() + 1` colapsa el viaje de ida y vuelta en un solo `UPDATE`, así que la base de datos mantiene el bloqueo de fila por ti. `Column::set_expr` construye la asignación tipada y `set_typed` la añade; `Column::set(value)` es la forma para un valor simple:

```rust
use rustango::core::F;
use rustango::sql::UpdaterPool as _;

let post_id: i64 = 42;
Post::objects()
    .eq("id", post_id)
    .update()
    .set_typed(Post::view_count.set_expr(Post::view_count.f() + 1_i64))
    .set_typed(Post::status.set("popular"))
    .execute(&pool).await?;

// Relaxed: the field by name and `F("col")`, checked at `.compile()`.
Post::objects()
    .eq("id", post_id)
    .update()
    .set_expr("view_count", F("view_count") + 1_i64)
    .execute(&pool).await?;
```

Tri-dialecto: emite `views = ("views" + $1)` en PG, ``views = (`views` + ?)`` en MySQL, idéntico en SQLite. La aritmética se pone entre paréntesis para que las operaciones anidadas se mantengan sin ambigüedad: `F("a") + F("b") * 2`.

Operadores soportados: `+ - * / %` más `& | ^ << >>` (a nivel de bits; XOR en SQLite emite un claro `OpNotSupportedInDialect` ya que SQLite no tiene símbolo XOR).

### Comparar dos columnas en un filtro

Filtra una columna contra otra, no contra un literal — p. ej. `Reservation start_date < end_date` para validar la coherencia de una fila, o `Inventory available > reserved` para encontrar filas con capacidad. El lado derecho puede ser una columna del mismo modelo, sola o en aritmética:

```rust
use rustango::core::{Column as _, F};

// `views > view_count * 2`; a column of another model does not compile.
let hot = Post::objects()
    .where_(Post::views.gt_expr(Post::view_count.f() * 2_i64))
    .where_(Post::view_count.lt_expr(Post::views))
    .fetch(&pool).await?;

// Relaxed: `F("col")` names the right-hand column. Combine with literal predicates.
let oversold = Post::objects()
    .where_(Post::views.lt_expr(F("view_count")))
    .where_(Post::is_active.eq(true))
    .fetch(&pool).await?;
```

La familia `*_expr` — `eq_expr`, `ne_expr`, `lt_expr`, `lte_expr`, `gt_expr`, `gte_expr` — refleja los métodos literales `eq`, `ne`, … pero toma una expresión en el lado derecho: una columna del mismo modelo (`Post::views`, `Post::views.f() * 2`), una referencia de columna por nombre (`F("col")`, `F("price") * 2`), o un resultado de función (siguiente sección).

### Funciones escalares — texto, matemáticas, manejo de NULL

`rustango::core::funcs` incluye builders para las funciones SQL más usadas. 72 builders escalares. Los más usados, agrupados:

| Grupo | Builders |
|---|---|
| **Texto** | `lower`, `upper`, `length`, `trim`, `ltrim`, `rtrim`, `concat`, `substr`, `replace` |
| **Matemáticas** | `abs`, `ceil`, `floor`, `round` (1 arg) / `round_to` (precisión de 2 args) |
| **NULL** | `coalesce`, `greatest`, `least`, `nullif` |

```rust
use rustango::core::funcs::{lower, upper, concat, coalesce, trim, abs, round};
use rustango::core::F;
use rustango::sql::UpdaterPool as _;

// Normalize on write.
User::objects()
    .eq("id", id)
    .update()
    .set_expr("email", lower(trim(F("email"))))
    .execute(&pool).await?;

// Build a derived column from two FKs + a literal.
User::objects()
    .update()
    .set_expr(
        "display_name",
        concat([F("first").into(), " ".into(), F("last").into()]),
    )
    .execute(&pool).await?;

// First non-NULL fallback.
User::objects()
    .update()
    .set_expr(
        "label",
        coalesce([F("nickname").into(), F("username").into(), "anonymous".into()]),
    )
    .execute(&pool).await?;

// Function on the WHERE rhs.
User::objects()
    .where_(User::email_norm.eq_expr(lower(F("email_norm"))))
    .fetch(&pool).await?;

// Functions compose freely — `abs(round(F("score") * 100))` is one Expr.
Player::objects()
    .update()
    .set_expr("score_int", abs(round(F("score") * 100_f64)))
    .execute(&pool).await?;
```

### Comportamiento tri-dialecto

La mayoría de las funciones emiten SQL idéntico entre PG / MySQL / SQLite. Las formas divergentes se manejan por dialecto de forma transparente:

| Builder | PG | MySQL | SQLite |
|---|---|---|---|
| `concat([a, b])` | `CONCAT(a, b)` | `CONCAT(a, b)` | `(a \|\| b)` |
| `substr(s, 1, 3)` | `SUBSTRING(s FROM 1 FOR 3)` | `SUBSTRING(s, 1, 3)` | `SUBSTR(s, 1, 3)` |
| `greatest([a, b])` | `GREATEST(a, b)` | `GREATEST(a, b)` | `MAX(a, b)` escalar |
| `least([a, b])` | `LEAST(a, b)` | `LEAST(a, b)` | `MIN(a, b)` escalar |

### Pasar argumentos mixtos a una función

Las funciones que toman una lista de argumentos (como `concat`) aceptan cualquier iterable de `Expr`. Los arrays de Rust deben contener un solo tipo, así que una mezcla de `F` (columna) y `&str` (literal) no verificará por sí sola — llama a `.into()` una vez por elemento para elevar cada uno a un `Expr`:

```rust
concat([F("first").into(), " ".into(), F("last").into()])
//          ^^^^^^ each element lifted to Expr
```

O construye un `Vec<Expr>` y pásalo directamente — misma forma, mismo resultado.

### Salvedades

- **`length` byte-vs-carácter**: PG devuelve caracteres en `TEXT`/`VARCHAR`, MySQL devuelve **bytes** (envuelve tú mismo la columna en `CHAR_LENGTH` si quieres el mismo conteo de caracteres en cada backend).
- **`round(x, n)` en PG**: la forma de 2 args de PG requiere `numeric`, no `double`. O pasa una columna entera o castea el float primero; MySQL y SQLite aceptan cualquiera de los tipos.
- **`greatest([single_arg])` / `least([single_arg])` en SQLite**: no soportado — el `MAX(x)` de SQLite con un argumento es la forma *agregada*, no la escalar. El writer devuelve `OpNotSupportedInDialect`. PG y MySQL aceptan la forma de un solo argumento como un no-op que devuelve `x`. Envuelve con al menos un literal para mantenerte portable.
- **`substr` con inicio negativo**: PG trata un negativo como "empieza desde la posición de carácter N" (efectivamente lo limita a 0); MySQL y SQLite tratan el negativo como "cuenta desde el final". Evita inicios negativos en código portable.

### Funciones de fecha y hora

Los builders `now()`, `extract_*` y `trunc_*` trabajan sobre fechas y timestamps. Úsalos para consultas de cohortes, agregados por bucket de tiempo y estampar la hora actual en la escritura — todo en la base de datos, sin hacer viajes de ida y vuelta de filas a través de la aplicación.

```rust
use rustango::core::funcs::{
    now, trunc_date, trunc_month,
    extract_year, extract_month, extract_weekday,
};
use rustango::core::F;

// 1. Stamp server-side current time on write.
Post::objects()
    .eq("id", id)
    .update()
    .set_expr("published_at", now())
    .execute(&pool).await?;

// 2. Extract year / month / weekday into denormalized indexable
// columns so cohort + day-of-week queries are cheap.
Signup::objects()
    .update()
    .set_expr("bucket_year", extract_year(F("created_at")))
    .set_expr("bucket_month", extract_month(F("created_at")))
    .set_expr("weekday", extract_weekday(F("created_at")))
    .execute(&pool).await?;

// 3. Filter on the stored bucket — typed integer comparison, uses
// the index, portable across all three dialects.
let friday_signups = Signup::objects()
    .where_(Signup::weekday.eq(5_i64))            // 5 = Friday (0=Sun)
    .fetch(&pool).await?;

// 4. For range filters where you'd be tempted to write
// `created_at >= trunc_year(now())` directly: don't. The function
// builders for `Trunc*` return text on MySQL/SQLite (see caveats
// below), so a column-vs-trunc comparison in WHERE only behaves
// well on PG. Compute the boundary in Rust instead and pass it as a
// typed literal — works the same on every backend and uses the
// index on `created_at`:
use chrono::{Datelike, TimeZone};
use rustango::sql::UpdaterPool as _;
let this_year = chrono::Utc::now().year();
let year_start = chrono::Utc.with_ymd_and_hms(this_year, 1, 1, 0, 0, 0).unwrap();

let recent = Order::objects()
    .where_(Order::created_at.gte(year_start))
    .fetch(&pool).await?;

// 5. `Trunc*` shines on the *write* side. `trunc_date` is the
// one trunc-family builder with identical SQL on every dialect
// (`DATE(x)`) — handy for grouping by day without the type-divergence
// caveat the year/month variants carry.
Order::objects()
    .update()
    .set_expr("day_bucket", trunc_date(F("created_at")))     // DATE column on every backend
    .set_expr("month_bucket", trunc_month(F("created_at")))  // see caveat
    .execute(&pool).await?;
// `month_bucket` should be `TIMESTAMPTZ` on PG and `VARCHAR(10)` /
// `TEXT` on MySQL/SQLite — parse client-side when reading if you
// need a typed `chrono::NaiveDate`.
```

**Emisión por dialecto:**

| Builder | PG | MySQL | SQLite |
|---|---|---|---|
| `now()` | `NOW()` | `UTC_TIMESTAMP(6)` | `strftime('%Y-%m-%dT%H:%M:%f000+00:00','now')` |
| `now_plus_secs(n)` | `NOW() + make_interval(secs => n)` | `DATE_ADD(UTC_TIMESTAMP(6), INTERVAL n SECOND)` | `strftime(…, 'now', n \|\| ' seconds')` |
| `extract_year(x)` | `CAST(EXTRACT(YEAR FROM x) AS INTEGER)` | `YEAR(x)` | `CAST(strftime('%Y', x) AS INTEGER)` |
| `extract_week(x)` | `EXTRACT(WEEK FROM x)` — ISO 8601, rango 1–53 | `WEEK(x, 3)` — ISO 8601 | ISO 8601, a partir del jueves de la semana |
| `extract_weekday(x)` | `CAST(EXTRACT(DOW FROM x) AS INTEGER)` | `(DAYOFWEEK(x) - 1)` | `CAST(strftime('%w', x) AS INTEGER)` |
| `extract_quarter(x)` | `EXTRACT(QUARTER FROM x)` | `QUARTER(x)` | `((CAST(strftime('%m', x) AS INTEGER) + 2) / 3)` |
| `trunc_date(x)` | `DATE(x)` | `DATE(x)` | `DATE(x)` |
| `trunc_year(x)` | `DATE_TRUNC('year', x)` → timestamp | `DATE_FORMAT(x, '%Y-01-01')` → **string** | `strftime('%Y-01-01', x)` → **string** |
| `trunc_month(x)` | `DATE_TRUNC('month', x)` → timestamp | `DATE_FORMAT(x, '%Y-%m-01')` → **string** | `strftime('%Y-%m-01', x)` → **string** |
| `trunc_day(x)` | `DATE_TRUNC('day', x)` → timestamp | `DATE(x)` → date | `date(x)` → text |

**Salvedades específicas de fecha/hora:**

- **El tipo de retorno de `trunc_year/month` diverge**: timestamp en PG, texto en MySQL/SQLite. Castea del lado de la aplicación al leer si necesitas un `chrono::NaiveDate` tipado — o guarda el bucket como un entero simple (`extract_year` + `extract_month`) y reconstrúyelo en código.
- **`extract_weekday` está normalizado a 0 = domingo** en los tres dialectos. El `DAYOFWEEK()` nativo de MySQL devuelve 1=domingo, así que el writer resta 1.
- **`extract_week` y `__week` son la semana ISO 8601** (inicio en lunes, 1–53) en los tres dialectos: 2023-01-01 es la semana 52.
- **`extract_quarter` en SQLite**: SQLite no tiene un token nativo de trimestre, así que el writer lo calcula a partir del mes: `((month + 2) / 3)`. Funciona en los tres dialectos.
- **Manejo de zona horaria**: el `EXTRACT` de PG opera en la zona horaria de la columna; el `YEAR()` de MySQL opera en la zona horaria de la sesión (`SET time_zone = ...`); SQLite no tiene soporte real de TZ — trata todo como UTC. Usa `TIMESTAMPTZ` en PG, `DATETIME` en MySQL con la TZ de sesión establecida, strings ISO-8601 en SQLite.

### Expresiones CASE WHEN

Construye un `CASE WHEN … THEN … ELSE … END` de SQL con los builders `case()` / `.when()` / `value()`. Úsalo para ordenamientos personalizados, columnas derivadas en `annotate`, valores predeterminados calculados en `update` y (combinado con `Sum`) agregados condicionales.

```rust
use rustango::core::case::{case, value};
use rustango::core::{Column as _, F};
use rustango::core::funcs::lower;
use rustango::sql::UpdaterPool as _;

// Custom ordering — published posts first, drafts last.
Post::objects()
    .update()
    .set_expr(
        "priority",
        case()
            .when(Post::status.eq("published"), 0_i64)
            .when(Post::status.eq("review"), 1_i64)
            .when(Post::status.eq("draft"), 2_i64)
            .default(99_i64),
    )
    .execute(&pool).await?;

let ordered = Post::objects()
    .order_by(&[("priority", false), ("id", false)])
    .fetch(&pool).await?;

// Computed default on update — drafts get a lowercased title for
// the label, everything else uses the title verbatim.
Post::objects()
    .update()
    .set_expr(
        "label",
        case()
            .when(Post::status.eq("draft"), lower(F("title")))
            .default(F("title")),
    )
    .execute(&pool).await?;

// AND / OR composition in the WHEN predicate.
let viral = Post::status.eq("published").and(Post::views.gt(1_000_i64));
Post::objects()
    .update()
    .set_expr(
        "label",
        case()
            .when(viral, value("viral"))
            .when(Post::status.eq("published"), value("live"))
            .default(value("pending")),
    )
    .execute(&pool).await?;
```

**Forma del builder:**

- `case()` — inicia un builder.
- `.when(condition, then)` — añade una rama. `condition` es cualquier cosa `Into<WhereExpr>` (típicamente `Column::eq()`, `.and()`, `.or()`); `then` es cualquier cosa `Into<Expr>` (literal, `F()`, llamada de función, `case()` anidado).
- `.default(expr)` — establece la rama opcional `ELSE`. Omitirla produce un `CASE` que devuelve `NULL` para las filas sin coincidencia (estándar SQL).
- `.build()` o `.into()` — finaliza en un `Expr` para `set_expr` / `eq_expr` / `annotate`.
- `value(literal)` — forma corta para `Expr::Literal(...)`. Opcional — los literales simples se convierten vía `Into<Expr>`, pero `value("…")` se lee explícitamente como "esto es un literal de string, no una referencia de columna".

**Emisión tri-dialecto:**

`CASE WHEN … THEN … [ELSE …] END` es estándar SQL-92 — emitido de forma idéntica entre PG, MySQL y SQLite. Sin despacho por dialecto en el writer.

**Salvedades:**

- **Ramas vacías**: `case().build()` sin llamadas a `.when(...)` se rechaza en el momento de emisión con `SqlError::EmptyCaseBranches`. SQL requiere al menos una cláusula `WHEN`. Una condición `WHEN` vacía (p. ej. `WhereExpr::And(vec![])`) se rechaza con `SqlError::EmptyCaseWhenCondition` por la misma razón.
- **Unificación de tipos entre ramas**: cada dialecto elige un tipo común de los valores `THEN` y `ELSE`. Mezclar tipos (`THEN 1_i64` + `ELSE "string"`) puede lanzar un error de cast en tiempo de ejecución o convertir de forma sorprendente. Mantente en un solo tipo por `CASE`.
- **Rendimiento**: cada fila evalúa los predicados `WHEN` en orden hasta que uno coincide (gana la primera coincidencia, por fila). El costo crece con el número de ramas y el costo de los predicados. Para muchos mapeos de string fijos, un join contra una pequeña tabla de búsqueda puede ser más barato y legible.

### Subconsultas (EXISTS, IN, escalar)

Incrusta una consulta dentro de otra, con los builders `Exists`, `Subquery` y `OuterRef`. Estos builders cubren la mayoría de los patrones de "¿existe una fila relacionada?" y "¿está este valor en ese conjunto?":

| Builder | Forma | Úsalo para |
|---|---|---|
| `exists(qs)` | `EXISTS (SELECT … FROM …)` | "Autores que tienen al menos un libro" |
| `not_exists(qs)` | `NOT EXISTS (SELECT …)` | "Autores sin libros" (anti-join) |
| `in_subquery(col, qs)` | `<col> IN (SELECT …)` | "Posts en cualquier categoría pública" |
| `not_in_subquery(col, qs)` | `<col> NOT IN (SELECT …)` | Inverso del anterior |
| `subquery(qs)` | `(SELECT …)` como escalar | Valor predeterminado calculado en `set_expr` |
| `outer_ref(col)` | `"<outer_table>"."<col>"` | Referenciar la fila externa desde dentro de cualquiera de los anteriores |

```rust
use rustango::core::subquery::{exists, not_exists, in_subquery, outer_ref};
use rustango::core::{Column as _, WhereExpr};

// "Authors with no books" — the canonical anti-join. Build the inner
// queryset first so its compile() catches typos; embed via not_exists.
let no_books = Book::objects()
    .where_(Book::author_id.eq_expr(outer_ref("id")))
    .compile()?;
let orphans = Author::objects()
    .where_raw(not_exists(no_books))
    .fetch(&pool).await?;

// "Authors who have a published book of more than 100 pages" — the
// inner predicate combines a correlation (outer_ref) with literal
// filters in the same WHERE.
let inner = Book::objects()
    .where_(Book::author_id.eq_expr(outer_ref("id")))
    .where_(Book::status.eq("published"))
    .where_(Book::pages.gt(100_i64))
    .compile()?;
let long_writers = Author::objects()
    .where_raw(exists(inner))
    .fetch(&pool).await?;

// Compose EXISTS with an OR.
let inner = Book::objects()
    .where_(Book::author_id.eq_expr(outer_ref("id")))
    .compile()?;
let featured = Author::objects()
    .where_raw(WhereExpr::Or(vec![
        Author::name.eq("Carol").into(),
        exists(inner),
    ]))
    .fetch(&pool).await?;
```

**La correlación anidada funciona.** OuterRef dentro de una subconsulta doblemente anidada se resuelve al ámbito envolvente *inmediato* — el writer mantiene una pila de ámbitos a medida que desciende, así que `EXISTS (Book WHERE id = outer.id AND EXISTS (Comment WHERE book_id = outer.id))` resuelve el `outer.id` interno a `Book.id`, no al `Author.id` más externo. Usa `outer_ref(...)` dos veces si realmente necesitas alcanzar dos ámbitos hacia arriba.

**Errores:**

- **`OuterRefOutsideSubquery`** — emitir `outer_ref("col")` en el nivel superior (no dentro de ningún envoltorio de subconsulta) es un error de programación. El writer lo señala ruidosamente con el nombre de la columna para que el sitio de llamada sea fácil de encontrar.

**Salvedades:**

- **Estrechamiento de proyección de `IN (SELECT …)`**: PG requiere estrictamente que el SELECT interno proyecte exactamente una columna para la forma `<col> IN (…)`. Estrecha el queryset interno con `values_list_flat`: `in_subquery("id", Book::objects().values_list_flat("author_id").compile()?)` proyecta solo `author_id` en cada backend. Un `QuerySet::compile()` simple proyecta todas las columnas del modelo, así que pásalo solo para un modelo de una sola columna.
- **El `subquery(...)` escalar requiere un interno de una columna y una fila**: el SQL emitido es `SET col = (SELECT …)` — si el interno produce más de una fila, la base de datos da error en tiempo de ejecución. Restríngelo vía `.limit(1)` y o bien estrecha la proyección con `values_list_flat` o diseña el interno en torno a una invariante de unicidad.
- **La validación en tiempo de compilación de la subconsulta vive en el queryset interno**: las erratas de columna se exponen en la llamada interna `queryset.compile()?`, no en el `compile()` de la consulta externa. Construye el interno primero y propaga `?`.

### Cuándo bajar a SQL crudo en su lugar

La tabla de arriba es una selección, no el conjunto completo. `funcs` también trae `cast`, la familia de texto completo (`to_tsvector`, `plainto_tsquery`, `websearch_to_tsquery`, `ts_rank`, `ts_headline`), rutas JSON (`json_path`, `json_path_indexed`, `json_array_length`) y hashes (`md5`, `sha1`, `sha256`). Las funciones de ventana son un módulo aparte, `rustango::core::window`, documentado más abajo. Las funciones trigonométricas son el hueco notable — para esas, y para lo que el árbol de expresiones no alcance, mira la sección [válvula de escape de SQL en crudo](#válvula-de-escape-a-sql-crudo) más abajo.

---

## Agregaciones

Cuenta, suma, promedia y agrupa filas. `.count()`, `.sum()`, `.avg()`, `.min()` y `.max()` devuelven un solo número; `.annotate(...)` más `.values(...)` construye consultas GROUP BY. Los resultados de agregación vuelven como `Vec<HashMap<String, SqlValue>>` en lugar de structs tipados, ya que la forma es dinámica.

```rust
use rustango::sql::CounterPool as _;

// COUNT
let n = Post::objects()
    .where_(Post::status.eq("published"))
    .count(&pool).await?;

// SUM / AVG / MIN / MAX — a typed column or its field name; each
// returns Option<U> (None when the filtered result set is empty).
let total_views = Post::objects().sum::<i64>(Post::view_count, &pool).await?;
let avg_views = Post::objects().avg::<f64>(Post::view_count, &pool).await?;
let max_views = Post::objects().max::<i64>("view_count", &pool).await?;

// Annotate + GROUP BY
use rustango::core::aggregates::{count_all, sum};

// "Views per author" — typed group and aggregate columns.
let by_author = Post::objects()
    .aggregate()
    .group_by(Post::author_id)
    .annotate("views", sum(Post::view_count).into())
    .order_by(Post::author_id.asc())
    .compile()?;
let rows = rustango::sql::fetch_aggregate_dict(&by_author, &pool).await?;
// rows: Vec<HashMap<String, SqlValue>> — { author_id: 1, views: 30 }, …

// Relaxed: "posts per author", `.values()` lists the GROUP BY columns.
let per_author = Sale::objects()
    .values(&["author_id"])
    .annotate("n", count_all().into())
    .compile()?;
```

### Cómo se infiere el GROUP BY

Rara vez escribes `GROUP BY` tú mismo — **Rustango** lo infiere de la forma de la consulta. Solo llamas a `.group_by(...)` para sobrescribir esa inferencia. La tabla muestra qué produce cada forma:

| Forma | Builder | `GROUP BY` resultante |
|---|---|---|
| **2 — values + agregado** | `.values(&["author_id"]).annotate("n", count_all().into())` | `GROUP BY "author_id"` |
| **3 — agregado suelto** | `.annotate("n", count_all().into())` | `GROUP BY` cada columna escalar no-agregada del modelo |
| **Solo ventana** | `.aggregate().annotate("rn", row_number()…)` | (sin `GROUP BY` — las funciones de ventana son por fila) |
| **Sobrescritura explícita** | `.aggregate().group_by("month").annotate(...)` | `GROUP BY "month"` — lo explícito gana |

El clasificador `AggregateExpr::is_aggregating()` distingue las variantes que colapsan filas (`Count` / `Sum` / `Avg` / `Max` / `Min` / `CountDistinct` / `StdDev*` / `Variance*` / `AnyValue` / `ArrayAgg` / `StringAgg` / `JsonbAgg` / `RelatedAggregate` — más los envoltorios recursivos `Filtered` / `Coalesced`) de `Window`, que es por fila. Solo las variantes que agregan disparan la inferencia de Forma 3.

```rust
use rustango::core::aggregates::{count_all, sum};

// Shape 2 — "monthly revenue per author".
Sale::objects()
    .where_(Sale::status.eq("paid"))
    .values(&["author_id", "month"])
    .annotate("total", sum("amount").into())
    .compile()?;
// → SELECT "author_id", "month", SUM("amount")::bigint AS "total"
//   FROM "sale" WHERE "status" = $1
//   GROUP BY "author_id", "month"

// Shape 3 — a bare .annotate() with no .values(): rustango adds every
// non-aggregate scalar column of the model to the GROUP BY.
Post::objects()
    .annotate("n", count_all().into())
    .compile()?;
// → SELECT <every Post column>, COUNT(*) AS "n"
//   FROM "post" GROUP BY <every Post column>
```

**Proyección pura.** `.values(cols)` *por sí solo* (sin anotación de agregado) devuelve `QueryError::ValuesRequiresAggregate` — esa vía está reservada para GROUP BY, y una anotación de ventana tampoco la satisface, porque una ventana no agrega. La proyección pura como diccionarios **ya está disponible**: usa `.values_dict(...)`, `.values_list(...)` o `.values_list_flat(...)`, descritos más arriba en *Seleccionar columnas concretas*. El propio mensaje de error los nombra.

### Agregados condicionales y estadísticos

Cuenta o suma solo las filas que coinciden con una condición, provee un fallback para resultados vacíos, y calcula desviación estándar / varianza. Encadena `.filter(...)` y `.default(...)` a cualquier builder de agregado.

```rust
use rustango::core::aggregates::{avg, count, count_all, stddev, sum};
use rustango::core::Column as _;

let rows = Post::objects()
    .aggregate()
    // COUNT(*) FILTER (WHERE is_active AND status = 'published')
    .annotate(
        "active_published",
        count_all()
            .filter(Post::is_active.eq(true).and(Post::status.eq("published")))
            .into(),
    )
    // COALESCE(SUM(price) FILTER (WHERE status = 'published'), 0)
    //   — returns 0 instead of NULL when the queryset is empty.
    .annotate(
        "revenue_or_zero",
        sum("price")
            .filter(Post::status.eq("published"))
            .default(0_i64)
            .into(),
    )
    .annotate("avg_pages", avg("pages").into())
    .annotate("page_stddev", stddev("pages").into())
    .compile()?;
let result = rustango::sql::fetch_aggregate_dict(&rows, &pool).await?;
```

**Builders** en `rustango::core::aggregates`:

| Builder | SQL |
|---|---|
| `count(col)` | `COUNT(col)` |
| `count_all()` | `COUNT(*)` |
| `count_distinct(col)` | `COUNT(DISTINCT col)` |
| `sum(col)` / `avg(col)` / `max(col)` / `min(col)` | los de siempre |
| `stddev(col)` / `stddev_pop(col)` | `STDDEV_SAMP` / `STDDEV_POP` |
| `variance(col)` / `variance_pop(col)` | `VAR_SAMP` / `VAR_POP` |

`col` es una columna tipada (`sum(Post::view_count)`) o el nombre de columna SQL (`sum("view_count")`). Cada uno devuelve un `AggregateBuilder` con dos modificadores encadenables:

- `.filter(predicate)` — envuelve en `FILTER (WHERE predicate)`. El predicado es cualquier `WhereExpr` (`.eq()` / `.and()` tipado / `WhereExpr::Or(...)` crudo), así que se compone de la misma manera que un WHERE normal.
- `.default(value)` — envuelve en `COALESCE(..., value)` para que un queryset vacío devuelva el valor predeterminado en lugar de `NULL`.

Llamar a ambas cadenas como `Coalesced` fuera de `Filtered`: `COALESCE(SUM(col) FILTER (WHERE p), 0)`. El orden de la cadena no importa — `.filter(p).default(0)` y `.default(0).filter(p)` producen el mismo IR.

**Emisión tri-dialecto:**

| Característica | PG | MySQL | SQLite |
|---|---|---|---|
| `Count` / `Sum` / `Avg` / `Max` / `Min` / `CountDistinct` | ✓ | ✓ | ✓ |
| `StdDev` / `StdDevPop` / `Variance` / `VariancePop` | ✓ | ✓ (8.0+) | ✗ `SqlError::AggregateNotSupportedInDialect` |
| `.filter(...)` — `FILTER (WHERE …)` nativo | ✓ | ✗ reescrito | ✓ (3.30+) |
| `.filter(...)` — fallback con `CASE WHEN` | — | ✓ `<agg>(CASE WHEN … THEN <arg> END)` | — |
| `.default(...)` — `COALESCE` | ✓ | ✓ | ✓ |

El writer aplica el cast int/float del dialecto (`::bigint`, `CAST(... AS SIGNED)`, etc.) alrededor de toda la expresión `FILTER` — `SUM(col)::bigint FILTER (...)` es un error de parseo de PG, así que la forma emitida es `(SUM(col) FILTER (...))::bigint`. La misma forma para `STDDEV_SAMP` / `VAR_SAMP` (devuelven NUMERIC en PG para entrada bigint).

**SQLite + StdDev/Variance:** SQLite no tiene agregados estadísticos incorporados, así que el writer rechaza con `SqlError::AggregateNotSupportedInDialect { aggregate, dialect: "sqlite" }`. Calcula la fórmula de varianza en código de aplicación si se necesitan estadísticas portables.

### Funciones de ventana

Calcula totales acumulados, rankings y deltas fila-sobre-fila sin colapsar filas, con `Window(expression, partition_by=, order_by=, frame=)`. Catorce funciones (`row_number`, `rank`, `dense_rank`, `lag`, `lead`, `first_value`, `last_value`, `ntile`, `sum_over`, `avg_over`, `min_over`, `max_over`, `count_over`, `count_column_over`) más frames ROWS/RANGE. Cada backend que **Rustango** soporta (PG ≥ 9.0, MySQL ≥ 8.0, SQLite ≥ 3.25) incluye sintaxis nativa `OVER (…)`, así que la emisión es uniforme.

```rust
use rustango::core::aggregates::max;
use rustango::core::window::{lag, rank, row_number};

// "Rank users by score within each tenant" — the canonical
// integration target.
let q = User::objects()
    .aggregate()
    .group_by("id")
    .group_by("tenant_id")
    .group_by("name")
    .group_by("score")
    .annotate("_a", max("id").into())  // satisfies GROUP BY on the projection
    .annotate(
        "tenant_rank",
        rank().partition_by("tenant_id").order_by(&[("score", true)]).into(),
    )
    .order_by(&[("tenant_id", false), ("score", true)])
    .compile()?;
let rows = rustango::sql::fetch_aggregate_dict(&q, &pool).await?;

// Day-over-day delta via LAG with a default for the first row.
let q = Event::objects()
    .aggregate()
    .group_by("id")
    .group_by("day")
    .group_by("count")
    .annotate("_a", max("id").into())
    .annotate(
        "prev_count",
        lag("count", 1, Some(SqlValue::I64(0)))
            .partition_by("user_id")
            .order_by(&[("day", false)])
            .into(),
    )
    .compile()?;

// Stable row index per group for "show me row N" pagination, with
// typed columns throughout.
let q = Post::objects()
    .aggregate()
    .group_by(Post::id)
    .group_by(Post::status)
    .group_by(Post::created_at)
    .annotate("_a", max(Post::id).into())
    .annotate(
        "rn",
        row_number()
            .partition_by(Post::status)
            .order_by(Post::created_at.desc())
            .into(),
    )
    .compile()?;
```

**Builders** en `rustango::core::window`:

| Builder | SQL | Args |
|---|---|---|
| `row_number()` | `ROW_NUMBER()` | — |
| `rank()` | `RANK()` | — |
| `dense_rank()` | `DENSE_RANK()` | — |
| `ntile(buckets)` | `NTILE(buckets)` | conteo de buckets |
| `lag(col, offset, default)` | `LAG(col, offset, default?)` | columna + offset + default opcional |
| `lead(col, offset, default)` | `LEAD(col, offset, default?)` | columna + offset + default opcional |
| `first_value(col)` | `FIRST_VALUE(col)` | columna |
| `last_value(col)` | `LAST_VALUE(col)` | columna |
| `sum_over(col)` | `SUM(col)` | columna |
| `avg_over(col)` | `AVG(col)` | columna |
| `min_over(col)` | `MIN(col)` | columna |
| `max_over(col)` | `MAX(col)` | columna |
| `count_column_over(col)` | `COUNT(col)` | columna |
| `count_over()` | `COUNT(*)` | — |

Cada uno devuelve un `WindowBuilder` con tres modificadores encadenables:

- `.partition_by(Post::col)` o `.partition_by("col")` — añade una columna `PARTITION BY`. Llama varias veces para particionamiento multi-columna.
- `.order_by(Post::col.desc())` o `.order_by(&[("col", desc)])` — añade columnas `ORDER BY` (`desc = true` → DESC). Una ventana no tiene ubicación de NULL, así que las claves `.nulls_last()` se rechazan aquí al compilar.
- `.frame(WindowFrame::rows(start, end))` — establece la cláusula de frame `ROWS`/`RANGE` opcional. `FrameBoundary::UnboundedPreceding` / `Preceding(n)` / `CurrentRow` / `Following(n)` / `UnboundedFollowing`.

El builder desciende vía `Into<AggregateExpr>` para que las funciones de ventana se compongan con `annotate()`. `Into<Expr>` también está implementado (el slot a nivel de IR para expresiones de ventana), pero **cada backend que **Rustango** soporta restringe las funciones de ventana a la lista `SELECT` y a la cláusula `ORDER BY` de una consulta** — no pueden aparecer en `WHERE` / `HAVING` / `GROUP BY` / `UPDATE SET` / `JOIN ON` / `RETURNING`. El writer no bloquea la emisión por esto, así que `set_expr("col", row_number())` compila a un SQL que la base de datos rechaza en ejecución. Construye las expresiones de ventana a través de `annotate()`; recurre a una subconsulta si necesitas alimentar un resultado de ventana a un filtro WHERE o a un UPDATE.

**Trampa del frame predeterminado de `LAST_VALUE`:**

Un `last_value(col).order_by(&[("x", false)])` simple emite `LAST_VALUE("col") OVER (ORDER BY "x")` y parece que debería devolver el último `col` de la partición. No lo hace — el frame de ventana *predeterminado* de SQL es `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW`, así que `LAST_VALUE` devuelve el valor de la **fila actual**, no la última fila de la partición. Para obtener el comportamiento intuitivo de "última fila de la partición", pasa un frame no acotado explícito:

```rust
use rustango::core::window::last_value;
use rustango::core::{FrameBoundary, WindowFrame};

last_value("score")
    .partition_by("tenant_id")
    .order_by(&[("created_at", true)])
    .frame(WindowFrame::rows(FrameBoundary::UnboundedPreceding, FrameBoundary::UnboundedFollowing))
```

`first_value` no tiene esta trampa — el inicio del frame predeterminado coincide con el inicio de la partición, así que la respuesta intuitiva sale sola.

**Annotate y GROUP BY:**

Un `annotate()` **solo de ventana** sobre `.aggregate()` ya no emite ningún `GROUP BY` — las ventanas son por fila, así que no hay nada que agrupar. Proyectar columnas de fila *junto a* una ventana sigue pasando por el aggregate-builder, y por eso los ejemplos de abajo listan cada columna en `.group_by(...)` y añaden `annotate("_a", max("id").into())` como no-op para mantener estable la identidad de fila. Esa forma sigue funcionando. Ojo: `.values(cols).annotate(window)` **no** funciona — una ventana no agrega y devuelve `ValuesRequiresAggregate`.

**Cláusulas de frame:**

```rust
use rustango::core::{FrameBoundary, WindowFrame};

// Running total over the last 7 rows:
let frame = WindowFrame::rows(FrameBoundary::Preceding(6), FrameBoundary::CurrentRow);

// Centered 11-row window:
let frame = WindowFrame::rows(FrameBoundary::Preceding(5), FrameBoundary::Following(5));
```

**Emisión tri-dialecto:**

`<fn>(args) OVER (PARTITION BY … ORDER BY … [frame])` es estándar SQL — idéntico entre PG, MySQL 8+ y SQLite 3.25+. La única peculiaridad: `LAG` / `LEAD` / `NTILE` requieren offsets/buckets enteros en PG (vincularlos como un parámetro bigint `$N` causa `function lag(bigint, bigint, bigint) does not exist`). El writer incrusta los literales enteros directamente en el SQL para esos slots; los argumentos de valor predeterminado se vinculan normalmente.

**Salvedades:**

- **`FILTER` + `Window` aún no soportado**: combinar `.filter(...)` con una función de ventana levanta `SqlError::NestedAggregateWrapper { wrapper: "Filtered(Window)" }` — la sintaxis subyacente varía según el tipo de función (PG permite `agg_fn() FILTER (WHERE …) OVER (…)` para funciones agregadas-de-ventana pero no para las de ranking), y al writer no se le ha enseñado el despacho. Registrado para un seguimiento si surge demanda.
- **`PercentRank` / `CumeDist` / `NthValue`** no están incluidas — SQL define más funciones de ventana de las que se cubren aquí. Las catorce de arriba sí; las tres faltantes aún no están disponibles.

### Filtrar sobre agregados (HAVING)

Una llamada `.filter(...)` después de `.annotate(...)` cae en `WHERE` o en `HAVING`, dependiendo de si el nombre coincide con un alias de agregado. Así que filtrar sobre una columna real añade un `WHERE`, mientras que filtrar sobre una anotación como `post_count` añade un `HAVING`:

```rust
use rustango::core::aggregates::count_all;
use rustango::core::Op;

// "Authors with > 10 published posts" — the canonical pattern.
// status='published' is on the model       → routes to WHERE.
// post_count > 10 references the annotation → routes to HAVING.
let q = Post::objects()
    .aggregate()
    .group_by("author_id")
    .annotate("post_count", count_all().into())
    .filter("status",     Op::Eq, "published")
    .filter("post_count", Op::Gt, 10_i64)
    .compile()?;
let rows = rustango::sql::fetch_aggregate_dict(&q, &pool).await?;
```

Emite, en PG:

```sql
SELECT "author_id", COUNT(*) AS "post_count"
FROM "post"
WHERE "status" = $1
GROUP BY "author_id"
HAVING COUNT(*) > $2
```

**La expresión de agregado se eleva a HAVING, no al alias del SELECT.** PG prohíbe estrictamente los alias en HAVING (solo se resuelve la expresión); MySQL + SQLite son más permisivos. El writer emite la forma elevada de manera uniforme en los tres para que la misma consulta funcione en todas partes.

**El orden de la cadena importa.** Llama a `.annotate(alias, ...)` ANTES del correspondiente `.filter(alias, ...)`. Si el orden se invierte, `filter()` busca en un registro de anotaciones vacío y encamina a `WHERE` — y el validador `resolve_pending` expone `UnknownField` en `compile()` porque el alias no es una columna real del modelo.

**Brecha del validador (coincide con la postura existente de agregados)**: los predicados HAVING encaminados por alias omiten el recorrido de columnas del schema del modelo. Los alias con errata se exponen en la base de datos, no en `compile()`. La misma brecha que `Sum("typo_col")` — preexistente y ortogonal.

**Ops soportadas en `.filter()` encaminado por alias:** el conjunto de comparación binaria (`Op::Eq` / `Ne` / `Lt` / `Lte` / `Gt` / `Gte`) **más** los predicados estándar SQL-92 que se componen contra un LHS de agregado de manera uniforme en todos los backends — `Op::In` / `NotIn`, `Between`, `IsNull`, `Like` / `NotLike`, `ILike` / `NotILike`. Cada uno emite la forma predecible:

```rust
use rustango::core::{Op, SqlValue};

// HAVING COUNT(*) IN ($1, $2, $3)
Post::objects()
    .aggregate()
    .group_by("author_id")
    .annotate("post_count", count_all().into())
    .filter("post_count", Op::In, SqlValue::List(vec![5_i64.into(), 10_i64.into(), 20_i64.into()]))
    .compile()?;

// HAVING COUNT(*) BETWEEN $1 AND $2
.filter("post_count", Op::Between, SqlValue::List(vec![5_i64.into(), 10_i64.into()]))

// HAVING COUNT(*) IS NULL  /  IS NOT NULL  (bool: true = IS NULL)
.filter("post_count", Op::IsNull, SqlValue::Bool(false))

// HAVING MAX("name") LIKE $1  /  ILIKE $1 (PG) / LOWER(MAX("name")) LIKE LOWER(?) (MySQL/SQLite)
.filter("max_name", Op::ILike, "SMITH%")
```

Las ops restantes — la familia de ops JSON (`JsonContains` / `JsonContainedBy` / `JsonHasKey` / `JsonHasAnyKey` / `JsonHasAllKeys`) y la igualdad null-safe (`IsDistinctFrom` / `IsNotDistinctFrom`) — aún necesitan writers específicos de dialecto que tomen un `&str` para el LHS, así que rechazan en `.compile()` con `QueryError::HavingOpNotSupported { alias, op }`. Para esas, baja a la forma tipada `.having(<TypedExpr>)` con un predicado pre-construido.

**Inflado del vector de parámetros con agregados no triviales**: cuando el alias apunta a una anotación `Filtered { Count, filter: pred }` o `Coalesced { Sum, default: 0 }`, el writer eleva la **expresión de agregado completa** a HAVING — incluyendo sus predicados internos y valores predeterminados. Sus literales vinculados obtienen slots de parámetro nuevos en HAVING, separados de la emisión en la lista SELECT. Concretamente:

```text
SELECT … COUNT(*) FILTER (WHERE "status" = $1) AS "published_count" …
HAVING COUNT(*) FILTER (WHERE "status" = $2) > $3
              -- "published" bound twice (once at $1, once at $2)
```

La semántica SQL no cambia (vuelven los mismos conteos de filas), pero `stmt.params().len()` crece por cada llamada `.filter()` que apunte a un alias no trivial. Para alias `COUNT(*)` (sin literales internos) el inflado es cero. Documéntalo si tu suite de tests fija conteos de parámetros.

---

## Joins y precarga de filas relacionadas

Trae el objetivo de una foreign key junto con la fila principal en una sola consulta, para no disparar una consulta extra por fila (el problema N+1). `.select_related(Comment::post)` carga la relación por adelantado (carga anticipada); ahí solo compila una columna `ForeignKey`. Un campo `ForeignKey<T>` entonces llega ya poblado en lugar de necesitar una búsqueda separada.

```rust
let comments = Comment::objects()
    .select_related(Comment::post)         // JOIN comment.post -> post.id
    .fetch(&pool).await?;
for comment in &comments {
    let post = comment.post.value().unwrap();    // already loaded
    println!("{}", post.title);
}

// Relaxed: the field path, checked at `.compile()`; it also follows
// several hops (`"post__author"`).
let comments = Comment::objects()
    .select_related("post")
    .fetch(&pool).await?;
```

`select_related` resuelve los campos FK en el momento de compilación del queryset. El campo `ForeignKey<T>` de cada fila vuelve cargado: `value()` devuelve el padre.

Para FKs inversas (parent.children), usa el método `_set` generado por la macro:

```rust
let author_posts = author.post_set(&pool).await?;
```

### Precargar relaciones muchos-a-muchos e inversas

Para una lista de padres, `fetch_with_prefetch_related` carga por nombre una relación muchos-a-muchos (`m2m(name = "tags", ...)`) o de FK inversa (`reverse_has(name = "items", ...)`). Ejecuta una consulta para los padres y otra para la relación, sea cual sea el número de padres.

`rustango::sql::fetch_with_prefetch_related(Post::objects(), "tags", &pool)` devuelve `Vec<(Post, Vec<Tag>)>`. Para filtrar u ordenar las filas relacionadas, pasa un queryset a `fetch_with_prefetch_related_filtered(Post::objects(), "tags", Tag::objects().order_by(&[("name", false)]), &pool)`; un límite en él se aplica a todos los padres juntos. `crates/rustango/tests/prefetch_related_tri.rs` ejecuta ambos en PostgreSQL, MySQL y SQLite.

- Las claves de los padres van en una sola lista `IN`, enlazada como un solo valor: un array de PostgreSQL, un array JSON en MySQL y SQLite. Las claves que esa lista no admite (fechas, decimales, UUID en SQLite) se enlazan una a una y se dividen en lotes al superar el límite de binds (65.535 en MySQL, 32.766 en SQLite).
- Una muchos-a-muchos une su tabla intermedia, así que una etiqueta compartida por muchos posts vuelve una vez bajo cada post. Funcionan claves enteras, `String` y `Uuid`.
- Una FK inversa se indexa por el `self_pk_column` de la relación, así que los hijos que apuntan a una columna única (`ForeignKey<Shop, String, rustango::col!(Shop::code)>`) se agrupan correctamente.
- Un nombre desconocido es `QueryError::UnknownField`; pedir el modelo hijo equivocado es `ExecError::PrefetchTargetMismatch`.

Para precargar por campo FK en lugar de por nombre de relación, pasa la columna FK tipada del hijo, que debe apuntar al modelo padre: `fetch_with_prefetch(Author::objects(), Post::author, &pool)`, o su nombre, `"author"`.

### Filtrar y contar a través de relaciones

`where_has(name)` conserva las filas con al menos una fila relacionada, `where_doesnt_have(name)` las que no tienen ninguna, y `where_has_count(name, Op::Gt, 3)` compara la cuenta. `name` es una relación `reverse_has`, `m2m` o `generic_has`; cada una es una subconsulta `EXISTS` / `COUNT`, igual en PostgreSQL, MySQL y SQLite. Se aplican los scopes globales y el borrado lógico del modelo relacionado, y una relación genérica también comprueba el content type.

`annotate_count(name)` añade una columna `<name>_count`; `annotate_sum(name, "column")`, `annotate_avg`, `annotate_max` y `annotate_min` añaden `<name>_sum_<column>` y así sucesivamente. Convierten el queryset en un `AggregateBuilder`, así que las filas son `HashMap<String, SqlValue>`, y se encadenan: `Author::objects().annotate_count("posts").annotate_sum("comments", "score")`. Sin filas relacionadas, una cuenta da `0` y las demás `NULL`. Una relación desconocida es `QueryError::UnknownField` en `compile()`.

### Réplicas de lectura y enrutamiento

Registra cada pool con un nombre una vez al arrancar: `rustango::orm::databases::register("default", primary)` y `register("replica", replica)`. `Post::objects().using("replica").fetch().await?` se ejecuta en ese pool. `.routed()` pregunta en cambio a los routers: implementa `DatabaseRouter` (`db_for_read` / `db_for_write` devuelven un alias o `None`), añádelo con `databases::register_router`, y gana el primer router que responde; sin respuesta se usa `"default"`. Ambos ofrecen solo terminales de lectura (`fetch`, `first`, `count`, `exists`), para que una escritura nunca acabe en una réplica por accidente; escribe con `&rustango::orm::databases::write_pool_for(Post::SCHEMA)`. Una lectura con bloqueo (`select_for_update`) a través de `.routed()` va al pool de escritura, donde el bloqueo se mantiene.

### Joins personalizados

Cuando el join no está impulsado por una foreign key — un predicado personalizado, un join no-equi, INNER en lugar de LEFT, un self-join, o unir por una columna que no es PK — usa `.join(Join::inner(…))`. Su campo `on` toma cualquier `WhereExpr`, así que `and()` / `or()` / `Not` / llamadas de función / columna-vs-columna / filtros literales se componen todos libremente.

```rust
use rustango::core::joins::aliased;
use rustango::core::{Join, Op, WhereExpr};

// "Posts that have at least one APPROVED comment" — INNER JOIN with
// an extra predicate inside the ON. Posts with no approved comment
// drop out; LEFT JOIN would keep them.
Post::objects()
    .join(Join::inner(
        Comment::SCHEMA,
        "c",
        WhereExpr::And(vec![
            // Column-on-column condition — both sides aliased.
            WhereExpr::ExprCompare {
                lhs: aliased("c", "post_id"),
                op: Op::Eq,
                rhs: aliased("post", "id"),
            },
            // Bare Filter — unqualified columns inside `on` resolve
            // to the joined alias ("c"), so this becomes
            // `"c"."is_approved" = $N`.
            Comment::is_approved.eq(true).into(),
        ]),
    ))
    .fetch(&pool).await?;
```

**Reglas de calificación de columna dentro de `on`:**

- **Columnas `Filter` / `ColumnFilter` simples + referencias de columna `F()`** se resuelven al alias del join (`<alias>` que pasaste). Esa es la lectura natural porque la mayor parte de un predicado ON trata sobre la tabla unida.
- **`aliased(alias, col)`** emite `"<alias>"."<col>"` explícitamente — usa esto para referencias cruzadas de vuelta a la tabla externa (`aliased("<outer_table>", "<col>")`) o a un alias previamente unido.
- **`WhereExpr::ExprCompare { lhs, op, rhs }`** es la forma correcta para comparaciones columna-vs-columna entre tablas, ya que ambos lados toman cualquier `Expr`.

> ⚠️ **PATRÓN PELIGROSO — filtros tipados del modelo EXTERNO dentro de `on`.**
> `Post::status.eq("draft").into()` produce un `WhereExpr::Predicate(Filter { column: "status", ... })` y **descarta la etiqueta del modelo `Post`** en el límite `Into<WhereExpr>`. La regla de auto-calificación de arriba entonces encamina mal ese filtro al **alias del join**, no a `Post`. Obtienes `"<joined_alias>"."status" = $N` — tabla equivocada — y el compilador no puede detectarlo. **Usa [`joins::col_filter`] para predicados contra cualquier columna cuya tabla no sea el alias predeterminado del join:**
>
> ```rust
> use rustango::core::joins::{aliased, col_filter};
> use rustango::core::Op;
>
> // SAFE: explicit alias on the LHS.
> col_filter("post", "status", Op::Eq, "draft")
> ```
>
> Reserva los filtros tipados simples (`Comment::is_approved.eq(true).into()`) solo para columnas del modelo UNIDO — nunca para columnas del modelo externo.

**Soporte tri-dialecto de JoinKind:**

| Tipo | PG | MySQL | SQLite |
|---|---|---|---|
| `Inner` | ✓ | ✓ | ✓ |
| `Left` (predeterminado) | ✓ | ✓ | ✓ |
| `Right` | ✓ | ✓ | ✗ `SqlError::JoinKindNotSupported` |
| `Full` | ✓ | ✗ | ✗ |

`Right` es fácil de sortear — intercambia los operandos y usa `Left`. `Full` en MySQL se emula normalmente con `(LEFT JOIN) UNION (RIGHT JOIN)` si realmente lo necesitas.

**Otros errores en tiempo de emisión:**

- **Predicado `on` vacío** (`WhereExpr::And(vec![])` o sin `ExprCompare`s) se rechaza con `SqlError::EmptyJoinOnCondition`. SQL requiere al menos un predicado booleano dentro de `ON`; la abreviatura auto-`true` del WHERE de nivel superior no aplica aquí.

**`project` es actualmente dato muerto en joins ad-hoc.**

El campo `Join.project` le dice al writer que emita columnas `<alias>"."<col>" AS "<alias>__<col>"` en la lista SELECT. Hoy solo `select_related` realmente las decodifica (vía el decoder de fila completa del objetivo de la FK); los joins ad-hoc emiten las columnas pero el decoder `Vec<MainModel>` las ignora, así que poblar `project` en un join ad-hoc solo añade bytes al cable. Déjalo como `vec![]` hasta que lleguen el estrechamiento de proyección + la decodificación de tuplas.

**Cuándo recurrir a joins ad-hoc:**

| Necesidad | Herramienta |
|---|---|
| Traer filas relacionadas junto con la fila principal | `select_related` |
| Cargar filas muchos-a-muchos o de FK inversa para una lista de padres | `fetch_with_prefetch_related` |
| Filtrar filas principales por un predicado de tabla relacionada | `exists(...)` / `not_exists(...)` |
| Filtrar vía INNER en lugar de LEFT, o con predicados ON extra | `.join(...)` |
| Self-join (p. ej. `employee.manager_id = manager.id`) | `.join(...)` |
| Anti-join (filas en A SIN coincidencia en B) | `not_exists(...)` |

`select_related` sigue siendo la herramienta correcta cuando el join es "sigue esta FK y proyecta todas sus columnas". Los joins ad-hoc son la válvula de escape cuando necesitas: clave de join que no es FK, INNER en lugar de LEFT, un predicado extra dentro del ON, o un self-join.

[`joins::col_filter`]: https://docs.rs/rustango/latest/rustango/core/joins/fn.col_filter.html

[`WhereExpr`]: https://docs.rs/rustango/latest/rustango/core/enum.WhereExpr.html

---

## Guardar solo algunos campos

Escribe solo los campos que cambiaste en lugar de cada columna. Un save normal reescribe cada columna que no es PK; `save_partial(&[...], &pool)` reescribe solo las que nombras.

```rust
let mut post = Post::objects().fetch(&pool).await?.pop().unwrap();
post.title = "new title".into();
post.save_partial(&["title"], &pool).await?;  // SET "title" = $1
                                                  // — leaves body, status, views untouched
```

Dos motivaciones:

* **Rendimiento.** Las filas anchas con columnas `TEXT` / `JSON` / `bytea` pagan por revincular y reescribir cada campo en cada `save()` incluso cuando solo uno mutó. `save_partial` mantiene la cláusula `SET` en exactamente lo que cambió.
* **Seguridad ante concurrencia.** Cuando dos escritores divergen tras una lectura compartida, el perdedor sobrescribe silenciosamente las ediciones del ganador en los campos que no tocó. Nombrar solo el campo que realmente cambiaste preserva el trabajo del otro escritor en todo lo demás.

```rust
// Writer A — flips title.
a.title = "from-A".into();
a.save_partial(&["title"], &pool).await?;

// Writer B — started from the same read, flips status.
// B's local `title` is stale, but it's not in the list, so A's
// write survives.
b.status = "from-B".into();
b.save_partial(&["status"], &pool).await?;
```

**Los nombres de campo son campos del struct del lado de Rust**, no columnas SQL — `["author_id"]` (no `["author"]` para un campo tipo FK). Los nombres de campo desconocidos devuelven `ExecError::Query(QueryError::UnknownField)`. Una lista vacía es un no-op (devuelve `Ok(0)` (filas afectadas) y registra un `tracing::warn!`): sencillamente no hay nada que escribir. Los modelos auditados (`#[rustango(audit(...))]`) estrechan la instantánea del log de auditoría al mismo conjunto de columnas — el log refleja exactamente lo que se escribió.

**Nota sobre auto-PK.** `save_partial` es solo-UPDATE; llamarlo sobre una PK `Auto::Unset` es un error de usuario (usa `insert` / `save` para ese caso). A diferencia de `save` que auto-despacha `Unset → insert`, este método asume que ya has insertado.

### Lista de campos verificada en tiempo de compilación

La forma con claves de string de arriba se adapta a listas de campos dinámicas (formularios de admin, payloads de API). Cuando la lista es fija en tu código, `save_partial_typed((Post::title, ...), &pool)` detecta campos mal escritos o renombrados en **tiempo de compilación** en lugar de en tiempo de ejecución:

```rust
post.save_partial_typed((Post::title, Post::slug), &pool).await?;
//                       ──────────  ──────────
//                       title_col   slug_col   ← distinct ZSTs
```

Cada `Post::<field>` es su propio tipo de tamaño cero — un slice homogéneo (`&[Post::title, Post::slug]`) no verifica en Rust, así que la API toma una **tupla** en su lugar. Las llamadas de un solo campo usan el idioma de la coma final: `(Post::title,)`. Las tuplas se soportan desde aridad 1 hasta 12 — más allá de eso, baja a `save_partial(&[&str], _)`.

Las tuplas entre modelos son un **error de compilación** — `(Post::title, Author::name)` falla la cota de trait `TypedFieldList<Post>` porque el `Column::Model` de `Author::name` es `Author`. Este es el valor principal sobre la forma con claves de string: los refactors de renombrado sobre un nombre de columna se exponen en el sitio de llamada tipado, no en tiempo de ejecución.

Internamente desciende a `save_partial` — mismo estrechamiento de auditoría, misma restricción `Auto::Unset`, misma semántica de no-op para lista vacía.

### Guardar solo si nadie más lo hizo

`save_partial` conserva los campos de otro escritor, pero en un campo que ambos cambiaron sigue ganando el último. Cuando una edición no debe caer encima de otra que nunca vio, mantén una columna de versión —un `updated_at` que asignas en cada escritura, o uno `auto_now`— y guarda con `save_if(column, expected, &pool)`, donde `column` es una columna tipada del modelo y `expected` un valor de su tipo. Solo escribe mientras `column` siga valiendo `expected`, en el mismo `UPDATE`, así que de dos escritores que leyeron la misma versión pasa exactamente uno: lee `let read = post.updated_at;`, cambia los campos y un nuevo `updated_at`, y luego `post.save_if(Post::updated_at, read, &pool).await?`.

Devuelve `SaveIf::Saved`, o `SaveIf::Stale` cuando la fila cambió (o ya no existe) y no se escribió nada; en un modelo auditado tampoco se audita nada. Un `expected` `None` equivale a `IS NULL`. `save_if_on(column, expected, executor)` hace lo mismo sobre una conexión o dentro de una transacción; un modelo auditado lo rechaza. Una PK `Auto::Unset` da `RowNotFound`: no hay fila guardada que proteger.

---

## Operaciones en lote

> `bulk_insert(rows, &pool)` y `upsert(&pool)` funcionan en todos los backends;
> `bulk_insert_on` / `upsert_on` reciben cualquier `SqlExecutor`. Pasado el límite
> de binds, una inserción masiva escribe por bloques dentro de una transacción.
> MySQL no tiene `RETURNING`, así que `bulk_insert` deja ahí vacíos los campos `Auto`, y
> en un modelo auditado `bulk_insert` y `upsert` se rechazan ahí con
> `ExecError::AuditUnsupported` (no se escribe nada).


> **Trampa — las ops en lote omiten los hooks por fila.** `bulk_insert`, `bulk_update`, el
> `.update().execute()` de queryset, y los borrados en conjunto (`delete_where`, `destroy`) se ejecutan como SQL basado en conjuntos: **no**
> disparan señales ni encaminan a través del borrado lógico. `bulk_insert` y `bulk_update`
> sí comprueban los `choices`, `max_length`, `min` / `max` y validadores con nombre de cada
> fila, y no escriben nada si uno falla. Baja a `save()` / `delete()` por fila cuando necesites las señales.

**Vaciar una tabla.** `Model::truncate(&pool)` ejecuta `DELETE FROM` en todos los backends y devuelve las filas borradas. Se aplica el `on_delete` de cada FK: mientras una fila `restrict` apunte a la tabla, falla con `ExecError::TruncateReferenced` y no cambia nada. `Model::truncate_cascade(&pool)` vacía además cada tabla que la referencia, de forma transitiva y sea cual sea su `on_delete`: `TRUNCATE … CASCADE` en PostgreSQL, un `DELETE` por tabla con las comprobaciones de FK desactivadas (MySQL) o diferidas (SQLite). Ninguno reinicia los ids. En MySQL y SQLite, una tabla que se referencia a sí misma con `restrict` puede rechazar un truncate simple; usa `truncate_cascade`. La cascada de PostgreSQL también alcanza tablas que la referencian en otros esquemas, como inquilinos en modo esquema que apuntan a una tabla compartida; MySQL y SQLite se quedan en la base de datos actual.

**Valores distintos por fila.** `Post::bulk_update(&posts, &["title", "status"], &pool)` escribe los valores propios de cada objeto para las columnas nombradas en una sentencia, emparejados por clave primaria, y devuelve las filas cambiadas. La clave primaria no puede ser una de las columnas (`QueryError::BulkUpdatePrimaryKey`); pasado el límite de binds escribe por lotes dentro de una transacción.

**Asignaciones que leen otras columnas.** `.update().set_expr("x", F("y")).set_expr("y", F("x"))` lee los valores antiguos en PostgreSQL y SQLite, así que intercambia. MySQL aplica `SET` de izquierda a derecha, así que el ORM ordena ahí las asignaciones para que lean valores antiguos, y rechaza lo que no puede ordenar: dos expresiones que leen la columna de la otra, como este intercambio, fallan con "UPDATE SET expressions that read each other's columns (a swap)" y no escriben nada.

Inserta, actualiza o elimina muchas filas en una sentencia en lugar de emitir una sentencia por fila. El import `as _` trae los métodos de un trait al ámbito sin nombrar el trait directamente. Una actualización masiva toma asignaciones tipadas con `set_typed`:

```rust
use rustango::sql::UpdaterPool as _;

// Bulk UPDATE — the same set for every matched row. `Post::status.set`
// checks the field and the value type at build time.
Post::objects()
    .where_(Post::status.eq("draft"))
    .update()
    .set_typed(Post::status.set("archived"))
    .set_typed(Post::view_count.set(0_i64))
    .execute(&pool).await?;

// Relaxed: `.set` takes the field name, checked at `.compile()`.
let thirty_days_ago = chrono::Utc::now() - chrono::Duration::days(30);
Post::objects()
    .where_(Post::status.eq("draft"))
    .where_(Post::created_at.lt(thirty_days_ago))
    .update()
    .set("status", "archived")
    .execute(&pool).await?;

// Bulk INSERT — rows first (a `&mut [Self]`), the pool second.
let mut rows: Vec<Post> = Vec::new(); // the posts to write
Post::bulk_insert(&mut rows, &pool).await?;

// Bulk DELETE
let stale = Post::objects().where_(Post::deleted_at.is_not_null()).compile_delete()?;
rustango::sql::delete_pool(&stale, &pool).await?;
```

---

## Insertar o actualizar (upsert)

Inserta una fila, o actualízala si ya existe una fila con la misma clave — un upsert. Emite el upsert nativo de la base de datos: `ON CONFLICT … DO UPDATE` en PostgreSQL y SQLite, `ON DUPLICATE KEY UPDATE` en MySQL.

El `.upsert_on(executor)` de instancia única entra en conflicto sobre el primer `unique_together` del modelo, si no sobre la **primary key**: con una PK `Auto::Unset` el servidor asigna una clave nueva (equivalente a `insert`); con una PK `Auto::Set` la fila se inserta si está ausente o se sobrescriben todas las columnas que no son PK si está presente.

```rust
// Upsert on the PK — INSERT, or UPDATE every non-PK column if the
// PK already exists.
post.upsert_on(&pool).await?;
```

En un conflicto, una columna `auto_now_add` conserva su valor almacenado, y `upsert` lo lee de vuelta en `self`. En MySQL eso cuesta un `SELECT` extra por PK.

En MySQL, `upsert` sobre un modelo cuya clave rellena Rust (`default_uuid_v7`) y que tiene un `unique_together` se rechaza con `ExecError::UpsertPkUnreadable` antes de escribir: en un conflicto la fila conserva su clave guardada, y MySQL no puede devolverla. Busca la fila por sus campos únicos y haz `save()`, o `insert` de una nueva.

Para hacer upsert sobre una clave única arbitraria, usa el helper en lote — toma las filas, las columnas objetivo del conflicto, las columnas a actualizar en conflicto, y el pool AL FINAL:

```rust
// ON CONFLICT (external_id) DO UPDATE SET title = EXCLUDED.title
Post::bulk_upsert(
    &[post],
    &["external_id"],          // conflict target (unique key)
    &["title"],                // columns to overwrite on conflict
    &pool,
).await?;
```

---

## Transacciones

> **No mezcles llamadas `&pool` dentro de una transacción.** Cada llamada entre
> `transaction_pool` y `commit` debe apuntar a la transacción (`&mut tx`). Un
> `&pool` / `fetch()` / `save(&pool)` perdido saca una *segunda* conexión y puede
> provocar un deadlock del pool bajo carga. Pasa la `tx` por todo, o usa
> `rustango::sql::atomic`.

Ejecuta varias escrituras como una unidad que o bien todas tienen éxito o todas hacen rollback. Abre una con `rustango::sql::transaction_pool(&pool)`: funciona en todos los backends. Lee con `fetch_on(&mut tx)` y escribe con los métodos `_tx` (`save_tx`, `insert_tx`, `delete_tx`), para que el trabajo caiga en la transacción abierta y no en una conexión nueva del pool.

```rust
let mut tx = rustango::sql::transaction_pool(&pool).await?;

let mut a = Account::objects()
    .where_(Account::id.eq(1))
    .fetch_on(&mut tx).await?
    .pop().unwrap();
let mut b = Account::objects()
    .where_(Account::id.eq(2))
    .fetch_on(&mut tx).await?
    .pop().unwrap();

a.balance -= 100;
b.balance += 100;
a.save_tx(&mut tx).await?;
b.save_tx(&mut tx).await?;

tx.commit().await?;
```

Descarta la `tx` sin llamar a `commit()` (p. ej. en un retorno anticipado con `?`) y la transacción hace rollback. Dentro de un bloque `atomic` sobre el mismo pool, `transaction_pool` devuelve `ExecError::InAtomic`: usa un `atomic` anidado para unirte al bloque, o `rustango::sql::own_transaction(&pool)` para trabajo que debe hacer commit por su cuenta. Para un hook post-commit, el ámbito es `rustango::sql::atomic(&pool, |tx| Box::pin(async move { … }))`, que auto-confirma en `Ok` y hace rollback en `Err` — y el hook en sí es `rustango::sql::on_commit(|| { … })`, llamado **dentro** de esa closure. `atomic` vacía la cola una vez confirmado el commit; llamar a `on_commit` fuera de un ámbito `atomic` hace panic en vez de descartar el callback. Dentro de la closure, `tx` es un `AtomicTx`: bloquéalo en cada sentencia, `insert_tx(&q, &mut *tx.lock().await?)`. Un `atomic(&pool, …)` anidado sobre el mismo pool corre en un savepoint sobre la misma conexión, y sus hooks esperan al commit más externo. El anidamiento es por objeto pool: pasa el pool de la petición. Dos bloques anidados a la vez (`join!`) o un `TxGuard` retenido durante la llamada devuelven `ExecError::NestedAtomic`; un savepoint fallido revierte todo con `ExecError::AtomicAborted`. Una tarea lanzada con `tokio::spawn` no hereda el bloque, así que un `atomic` allí confirma por su cuenta. PostgreSQL se ralentiza a partir de 64 savepoints en una transacción, así que evita anidar en bucles calientes; en MySQL un deadlock dentro de un bloque anidado revierte toda la transacción, y las sentencias del ORM posteriores devuelven `ExecError::AtomicAborted`. En MySQL, DDL / `TRUNCATE` / `LOCK TABLES` confirman implícitamente y `atomic` devuelve `ExecError::AtomicEndedEarly` con escrituras ya confirmadas. MySQL y SQLite deshacen solo la sentencia fallida (clave duplicada, `SQLITE_BUSY`), así que una closure que ignora el error y devuelve `Ok` confirma el resto; en PG una lectura o sentencia cruda fallida aborta toda la transacción, mientras que una escritura del ORM fallida se deshace con su propio savepoint.

La guía [Transacciones](transactions.md) cubre `atomic` por completo: qué se une a un bloque, fallos por backend, niveles de aislamiento y ajustes (`atomic_with`), carreras de `get_or_create_tx`, las formas `_on`, DDL y cancelación.

---

## Muchos-a-muchos

Relaciona muchas filas con muchas otras a través de una tabla de unión — una relación muchos-a-muchos. Declara la relación en el modelo, luego usa el accessor generado para añadir, quitar, establecer o listar los ids enlazados.

```rust
#[rustango(
    table = "posts",
    m2m(name = "tags", to = "tags", through = "post_tags",
        src = "post_id", dst = "tag_id"),
)]
pub struct Post { ... }
```

Usa el accessor auto-generado:

```rust
let tag_ids: Vec<i64> = post.tags_m2m().all(&pool).await?;
post.tags_m2m().add(42, &pool).await?;
post.tags_m2m().remove(42, &pool).await?;
post.tags_m2m().set(&[1, 2, 3], &pool).await?;        // replace all
post.tags_m2m().clear(&pool).await?;
let has = post.tags_m2m().contains(42, &pool).await?;
```

`all` devuelve ids `i64`; para claves `String` o `Uuid` usa `all::<K>(&pool)`.

La tabla de unión (`post_tags`) es auto-creada por `dbmigrate make` con una PK compuesta + dos FKs `ON DELETE CASCADE`. `set` solo borra los enlaces que se van e inserta los nuevos. Para un `id` o columnas extra en las filas de enlace, nombra un modelo: `through = PostTag` (ver [Muchos-a-muchos a través de un modelo](models.md#muchos-a-muchos-a-través-de-un-modelo)).

### Muchos-a-muchos polimórfico

`generic_m2m(name = "labels", through = "taggables", pk_column = "taggable_id", ct_column = "taggable_type", related_column = "tag_id", to = "tag")` permite que varios modelos (`Post`, `Video`) compartan una tabla pivote y un conjunto relacionado. `post.labels_m2m()` tiene los mismos `all` / `add` / `remove` / `set` / `clear` / `contains` de arriba, limitados al content type del dueño, y borrar un dueño borra sus filas del pivote. `dbmigrate make` crea el pivote: las tres columnas, todas NOT NULL y juntas la clave primaria; `to` (la tabla relacionada) da a `related_column` el tipo de clave de esa tabla y una FK `CASCADE`, si no es un `BIGINT`. Los dueños que comparten un pivote deben declarar las mismas columnas y tener el mismo tipo de clave. Si la tabla es tuya (un modelo propio, o SQL crudo), pon `auto_create = false`. Los content types deben estar sembrados: llama a `rustango::orm::contenttypes::ensure_seeded(&pool)` al arrancar (`migrate-tenants` lo hace por tenant), o `add` falla con `ExecError::ContentTypeNotRegistered`.

### Modelos proxy

`#[rustango(proxy)]` declara un segundo modelo sobre la tabla de otro: los mismos campos, sin tabla ni migración propias. Dale sus propios `global_scope` o métodos, como un `PublishedPost` que solo ve filas publicadas; las inserciones a través de él van a la misma tabla. Recibe su propia fila de content type, así que las relaciones genéricas lo distinguen.

### Relaciones genéricas

Un hijo que puede apuntar a cualquier modelo lleva un id de content type y una clave: `#[rustango(generic_fk(name = "target", ct_column = "content_type_id", pk_column = "object_pk"))]` en un struct con los campos `content_type_id: i64` y `object_pk: i64`. Un padre declara el lado inverso con `generic_has(name = "comments", child = "Comment", ct_column = "content_type_id", pk_column = "object_pk")`, que usan `where_has` y `annotate_count`. El content type de un modelo viene de `rustango_content_types`; siémbralo al arrancar con `rustango::orm::contenttypes::ensure_seeded(&pool)` (idempotente; `migrate-tenants` lo ejecuta por tenant) y lee uno con `ContentType::get_for_model::<Post>(&pool)`.

---

## JSON / JSONB

Almacena y consulta un documento JSON en una columna. Declara el campo como `serde_json::Value` (el tipo JSON genérico), luego consulta dentro de él con `json_contains` o un filtro de path.

```rust
#[derive(Model)]
pub struct Event {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(default = "'{}'")]
    pub data: serde_json::Value,
}
```

El default se escribe tal cual; en MySQL se convierte en `('{}')`, el default de expresión que necesita una columna JSON.

Consulta el contenido JSON:

```rust
use rustango::core::{Expr, Op, SqlValue, WhereExpr};
use rustango::core::funcs::json_path;
use rustango::core::{JsonAs, F};

let with_email = Event::objects()
    .where_(Event::data.json_contains(serde_json::json!({"email_set": true})))
    .fetch(&pool).await?;

// Path extract — `json_path(F("data"), &["type"], JsonAs::Text)` builds the
// `data ->> 'type'` text-extract LHS; compare it via `where_raw`.
let typed = Event::objects()
    .where_raw(WhereExpr::ExprCompare {
        lhs: json_path(F("data"), &["type"], JsonAs::Text),
        op: Op::Eq,
        rhs: Expr::Literal(SqlValue::String("user.created".into())),
    })
    .fetch(&pool).await?;

// Lookups por ruta de claves (ver abajo): tipados por el valor.
let adults = Event::objects()
    .filter("data__user__age__gte", 18_i64)
    .filter("data__status", "open")
    .exclude("data__flags__beta", true)
    .fetch(&pool).await?;
```

Lee/escribe tipos de Rust vía `serde_json::from_value` / `to_value`.

### Lookups por ruta de claves

`filter` lee dentro de un campo JSON con `__`: los segmentos del medio son
claves, y el último es un lookup cuando nombra uno. El tipo del valor elige
cómo se compara la clave: un número como número JSON, un string como string
JSON, un bool como `true` / `false`.

El ejemplo de arriba muestra la forma: `filter("data__user__age__gte", 18_i64)`,
`filter("data__status", "open")` o `exclude("data__flags__beta", true)`.

Lookups: `exact`, `ne`, `gt`, `gte`, `lt`, `lte`, `in`, `not_in`, `isnull`,
los de string (`iexact`, `contains`, `icontains`, `startswith`, …) con un valor
string, y `contains` con un valor JSON. Un segmento de dígitos es una clave
(`data__0__name`). Una clave que se llama como un lookup (`data__gt__x`) necesita
`funcs::json_path(F("data"), &["gt", "x"], JsonAs::Number)`. `JsonAs::Json` y
`Text` leen un valor; `String`, `Number` y `Bool` solo tipan una comparación.

| lookup | clave ausente | JSON null | otro tipo JSON |
|---|---|---|---|
| `isnull=true` | coincide | coincide | no |
| `isnull=false` | no | no | coincide |
| `exact`, `ne`, `gt`, … | no | no | no |

`ne` significa que la clave tiene un valor de ese tipo que es distinto. Una
prueba de ruta de claves nunca es NULL (incluidos `exact`, `ne` y `contains` con
valor JSON), así que `exclude` devuelve exactamente las filas que `filter` no
devuelve. Una lista `not_in` vacía coincide con todas las filas.

Notas por backend:

- `exact` y `ne` sobre strings distinguen mayúsculas en todas partes; los lookups `i*` las pliegan en ambos lados.
- MySQL guarda un decimal JSON como double, y SQLite lee todo no entero como double; los enteros se comparan exactamente en todos los backends. MySQL y MariaDB comparan el número enlazado como `DECIMAL(65,30)`; uno con más de 35 dígitos enteros o 30 decimales se rechaza con un error en lugar de coincidir redondeado.
- SQLite lee un texto JSON no válido como clave ausente en lugar de lanzar un error.
- Los rangos de strings (`gt` sobre un string) siguen la collation de la columna en PostgreSQL y el orden de bytes en los demás.

Índices que sirven a estos lookups:

| backend | `exact` | rangos e `in` |
|---|---|---|
| PostgreSQL | `CREATE INDEX ON event USING gin (data)` | `CREATE INDEX ON event ((data -> 'user' -> 'age'))`; strings: `((data -> 'user' ->> 'name'))` |
| MySQL / MariaDB | ningún índice sirve a la ruta de claves; añade una columna generada indexada para la clave y filtra sobre esa columna | igual |
| SQLite | `CREATE INDEX ON event (json_extract(data, '$.user.age'))` | igual |

Los backends difieren en dos puntos:

- `json_contains` da las mismas filas en PostgreSQL y MySQL cuando el valor tiene la forma de la columna en cada clave (`{"tags": ["a"]}` contra `{"tags": ["a", "b"]}`). MySQL también encuentra un escalar dentro de un array (`{"tags": "a"}`); PostgreSQL no. SQLite no tiene contención.
- `Event::data.contains(..)` / `icontains(..)` y los `search_fields` del admin comparan contra el texto JSON guardado. Eso coincide solo dentro de una clave o un valor de cadena (`icontains("alice")`): SQLite guarda `{"a":1}`, PostgreSQL y MySQL imprimen `{"a": 1}`, con las claves ordenadas de más corta a más larga y luego por bytes; SQLite conserva el texto que escribió rustango.

---

## Borrado lógico (soft delete)

Marca una fila como eliminada estableciendo un timestamp en lugar de removerla — un borrado lógico (soft delete). Marca la columna de timestamp con el atributo `#[rustango(soft_delete)]` (una anotación de derive que le dice a la macro cómo tratar el campo):

```rust
#[derive(Model)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub title: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}
```

Uso:

```rust
let mut post = Post::find_or_fail(1, &pool).await?;
post.soft_delete(&pool).await?;        // sets deleted_at = NOW()
post.restore(&pool).await?;            // sets deleted_at = NULL
post.force_delete(&pool).await?;       // real DELETE

let live = Post::objects().fetch(&pool).await?;                  // soft-deleted rows hidden
let all = Post::objects().with_trashed().fetch(&pool).await?;    // every row
let trash = Post::objects().only_trashed().fetch(&pool).await?;  // soft-deleted rows only
```

Estos reciben el `&Pool` y funcionan en los tres backends; `soft_delete_on` / `restore_on` son las formas executor, en todos los backends (para pasar una transacción). El botón "Delete" del admin borra en suave cualquier modelo que tenga la columna.

Un modelo con borrado lógico oculta por defecto sus filas borradas en cada consulta. La columna añade un global scope implícito llamado `"soft_delete"` (`GlobalScope::SOFT_DELETE`), así que la regla es la de los global scopes: se aplica a todo `QuerySet` — fetch, `count`, `exists`, agregados, `update` y `delete` masivos —, a los atajos de `Model` construidos sobre uno (`all`, `find`, `count`, `destroy`, `delete_where`, …) y a los filtros y conteos de relación hacia el modelo (`where_has`, `annotate_count`, un accesor de relación inversa, los hijos precargados). `.with_trashed()` lo levanta, `.only_trashed()` deja solo las filas borradas, y `.active()` vuelve a poner el filtro incluso tras `.without_global_scopes()`; gana la última de las tres llamadas. `.without_global_scope("soft_delete")` y `.without_global_scopes()` también lo levantan.

Las lecturas que parten de una fila que ya tienes siguen viendo una fila borrada: los métodos de instancia por clave primaria (`fresh`, `refresh_from_db`, `save`, `save_partial`, `delete`, `increment`, `soft_delete`, `restore`), el `get` de una `ForeignKey` directa y `select_related`. El admin, el `ViewSet` y las vistas de plantilla ocultan las filas borradas igual.

Un find-or-create (`get_or_create`, `first_or_create`, `update_or_create`, sus formas `_tx`, `find_or_insert`) que no encuentra ninguna fila viva pero sí una borrada devuelve `ExecError::SoftDeleted` y no escribe nada, así que nunca duplica ni sobrescribe esa fila. Restáurala, o búscala con `.with_trashed()`.

Los global scopes se aplican a todo `QuerySet` y a los atajos de `Model` construidos sobre uno (`count`, `exists`, `destroy`, `delete_where`, …). No se aplican a `Model::truncate`, que vacía toda la tabla, ni a los métodos de instancia por clave primaria (`save`, `save_partial`, `delete`, `soft_delete`, `restore`): esos actúan sobre la fila que ya tienes.

---

## Rastro de auditoría

Registra quién cambió qué campos y cuándo, automáticamente en cada save y delete — un historial de cambios por fila. Anota el modelo con los campos a rastrear:

```rust
#[derive(Model)]
#[rustango(audit(track = "title, body, status"))]
pub struct Post { ... }
```

Cada save/delete escribe una fila en `rustango_audit_log` con un diff JSONB `before / after` para los campos listados. Establece la fuente por petición:

```rust
use rustango::orm::audit::{with_source, AuditSource};

with_source(
    AuditSource::User { id: user_id.to_string() },
    async {
        post.save(&pool).await
    },
).await?;
```

El panel de historial por fila del admin lee de esta tabla; el feed entre modelos está en `<admin prefix>/__audit` (`Builder::audit_url` lo cambia; el admin de tenant usa `RouteConfig::audit_url`, por defecto `/audit`).

Las filas auditadas que elimina una FK `on_delete = "cascade"` reciben una entrada `delete`, leída antes del borrado dentro de su transacción. Las filas cambiadas por `set_null` / `set_default` reciben una entrada `update`, y `Model::truncate` / `truncate_cascade` escriben una entrada agrupada por cada tabla auditada que cambian. Funciona en los caminos de pool y de transacción (`delete`, `PoolTx`, `PoolConn`), de 500 filas borradas en 500: las filas en cascada de cada bloque se leen con `FOR UPDATE` y se guardan en memoria con sus entradas hasta que se borra el bloque. En un executor sqlx crudo (`delete_on(&mut pg_conn)`) ese borrado se rechaza con `ExecError::AuditUnsupported`. Una FK `DEFERRABLE INITIALLY DEFERRED` solo propaga en cascada en el commit, así que sus filas no reciben entradas.

Limpieza:

```rust
rustango::orm::audit::cleanup_older_than(&pool, 90).await?;  // delete > 90 days
rustango::orm::audit::cleanup_keep_last_n(&pool, 50).await?; // keep most recent 50/row
```

```bash
manage audit-cleanup --days 90
manage audit-cleanup --keep-last 50 --tenant acme
```

Los helpers toman `&Pool` y funcionan en los tres backends. El verbo `audit-cleanup` recorta el log de auditoría de la app. Con tenancy recorta el log del registro y el de cada tenant activo; `--tenant <slug>` o `--registry` (ambos necesitan la feature `tenancy`) lo acotan, y un `N` de 0 o menos necesita `--yes`.

---

## Válvula de escape a SQL crudo

Baja a SQL escrito a mano cuando el query builder no puede expresar lo que necesitas. Las macros de `sqlx` ejecutan una consulta y decodifican el resultado en una tupla, un `Model` tipado, o nada:

```rust
use rustango::sql::sqlx;

// sqlx runs on one driver's pool. Take it with `as_sqlite()` (or
// `as_postgres()` / `as_mysql()`) and write that backend's SQL.
let db = pool.as_sqlite().ok_or("not a SQLite pool")?;

// Raw query → typed rows
let rows = sqlx::query_as::<_, (i64, String)>("SELECT id, title FROM posts WHERE views > ? ORDER BY views DESC")
    .bind(1000)
    .fetch_all(db)
    .await?;

// Raw with model decoding
let posts: Vec<Post> = sqlx::query_as::<_, Post>("SELECT * FROM posts WHERE complicated_condition")
    .fetch_all(db)
    .await?;

// Raw without rows (DDL / DML)
sqlx::query("VACUUM").execute(db).await?;
```

sqlx 0.9 acepta un literal de cadena tal cual. El texto SQL construido en tiempo de ejecución debe envolverse:
`sqlx::query(sqlx::AssertSqlSafe(sql))`. Construye solo nombres en ese texto y mantén cada valor en un bind.

Para SQL crudo programático dentro de la capa de consulta de **Rustango** (tri-dialecto; toma el SQL, un `Vec<SqlValue>` de binds, y luego el pool AL FINAL, y devuelve `Vec<T>`). Su gemelo de escritura también toma el pool al final: `raw_execute_pool(sql, binds, &pool)` devuelve las filas afectadas.

```rust
use rustango::sql::raw_query_pool;

let rows = raw_query_pool::<(i64,)>(
    "SELECT COUNT(*) FROM posts WHERE complicated",
    vec![],
    &pool,
).await?;
let count = rows.first().map(|r| r.0).unwrap_or(0);
```

`raw_query_on` y `raw_execute_on` aceptan los mismos argumentos pero se ejecutan sobre lo último que pasas: un `&Pool`, un `&mut PoolTx` o un `&mut PoolConn` que tienes de `pool.acquire().await?`. Usa una conexión retenida cuando varias sentencias deban compartir una sesión sin transacción: un advisory lock o `GET_LOCK` de MySQL alrededor de DDL, variables `SET`, tablas temporales. La conexión es tuya; nada más se ejecuta en ella entre tus llamadas.

### Filas sin struct

Un informe suele ejecutar SQL que se construye en tiempo de ejecución, así que no hay un struct de Rust para leerlo. `raw_query_rows` lee cada celda según el tipo que indica la base de datos, y te da también los nombres de las columnas:

```rust
use rustango::sql::raw_query_rows;

let report = raw_query_rows("SELECT id, email FROM users", vec![], &pool).await?;
println!("{}", report.columns().join(","));   // los nombres, aunque no haya filas
for row in report.rows() {
    println!("{:?}", row.get("email"));        // Some(String("ada@example.com"))
    println!("{}", row.to_json());             // {"id":1,"email":"ada@example.com"}
}
```

Cada celda es un `SqlValue`: un entero sigue siendo un entero, un `DECIMAL` es un `Decimal`, un `DATETIME` es una hora UTC y `NULL` es `SqlValue::Null`. Dos bases de datos saben menos de lo que quisieras: MySQL no tiene un booleano de verdad, así que recibes `0` o `1`, y SQLite no tiene tipo decimal, así que recibes el número o el texto que guardó. Un tipo sin valor en Rust (un `interval` de PostgreSQL) es un error que nombra la columna: conviértela a texto en el SQL.

### El id de la fila nueva

`raw_insert_id(sql, binds, "id", &pool)` ejecuta un `INSERT` de una fila y devuelve su id nuevo. No escribas `RETURNING`; se añade donde la base de datos lo tiene.

```rust
use rustango::sql::raw_insert_id;

let d = pool.dialect();
let sql = format!("INSERT INTO notes (body) VALUES ({})", d.placeholder(1));
let id = raw_insert_id(&sql, vec!["hello".into()], "id", &pool).await?;
```

Un insert que saltó su fila (`ON CONFLICT DO NOTHING`, `INSERT IGNORE`) no tiene id: el error responde `true` a `is_not_found()`.

### El tiempo según el reloj de la base de datos

Un *lease* es una reserva que termina sola: «este trabajo es mío durante 30 segundos». Si cada servidor usara su propio reloj, dos servidores podrían no estar de acuerdo en cuándo termina, como dos personas con relojes distintos. Con `now_plus_secs` la suma la hace la base de datos, así que hay un solo reloj:

```rust
use rustango::core::funcs::{now, now_plus_secs};
use rustango::core::Column as _;
use rustango::sql::UpdaterPool as _;

Job::objects()
    .where_(Job::lease_until.lt_expr(now()))          // la reserva vieja terminó
    .update()
    .set_expr("lease_until", now_plus_secs(30_i64))   // mío durante 30 segundos
    .execute(&pool)
    .await?;
```

Un número negativo va hacia atrás en el tiempo. En SQL crudo escribe lo mismo con `pool.dialect().utc_now_sql()` y `pool.dialect().utc_now_plus_secs_sql(&placeholder)`.

---

## Carga perezosa de FK

Una foreign key empieza conteniendo solo la clave relacionada, y traes la fila relacionada completa solo cuando la pides (carga perezosa). `key()` siempre está; `value()` es `Some` cuando la fila está cargada. Llama a `.get(&pool)` para cargarla bajo demanda. Para un lote entero, usa `select_related` (arriba) para precargarlos en una consulta y saltarte el fetch por fila.

```rust
let mut post = Post::objects().find_or_fail(1, &pool).await?;

// A fetched FK holds just the key; `value()` is `Some` once loaded.
match post.author.value() {
    Some(author) => println!("author = {}", author.name),
    None => println!("author id = {}", post.author.key()),
}

// Force-load
let author = post.author.get(&pool).await?;     // fetches if not loaded yet
```

`get` toma el `&Pool` multi-backend, y `get_on(executor)` toma una conexión o transacción.

`ForeignKey<T, K, On>` es un struct con campos privados. Sus métodos:

| Método | Qué hace |
|---|---|
| `ForeignKey::new(key)` (o `key.into()`) | una referencia sin cargar |
| `ForeignKey::from_parent(row)` | una cargada, con la clave de la fila; una fila sin guardar devuelve `UnsavedRow`, que nombra la columna que faltó |
| `key()` / `into_key()` | la clave, por referencia / por valor |
| `is_loaded()` | si se tiene la fila padre |
| `value()` / `into_value()` | la fila padre como `Option`, por referencia / por valor |
| `get(&pool)` / `get_on(executor)` | carga el padre bajo demanda; `get_on` toma una conexión o transacción |

Dos foreign keys son iguales cuando sus claves lo son, cargadas o no; `Hash` también usa solo la clave.

Una foreign key a una columna única que no es la clave primaria nombra esa columna en su tipo. Usa el nombre del campo Rust: `ForeignKey<Country, String, rustango::col!(Country::code)>`. El tipo de clave debe ser el de la columna (`i32` para una clave `i32`); si no, es un error de compilación en el modelo. `col!` solo nombra un campo `primary_key` o `unique` del destino, y `on = "…"` en un campo `ForeignKey` es un error de compilación: nombra la columna en el tipo. `get` y `get_on` cargan por la columna que nombra el tipo de la clave, así que dos foreign keys a un modelo en columnas distintas cargan ambas.

Usa `select_related("author")` sobre el queryset para precargar un lote.

---

## Cuatro maneras de filtrar

Hay cuatro maneras de expresar un filtro; elige según el contexto. Las columnas tipadas se verifican en tiempo de compilación y son las mejores para el código de aplicación; la forma de string `field__lookup` es la sintaxis indicada para el admin y CRUD genérico; `filter_op` es para cuando ya tienes un `Op` en la mano; la query string de HTTP impulsa la API pública.

```rust
// 1. HTTP query string (set via ViewSet filter_fields)
//    GET /api/posts?author_id=42&status__ne=archived

// 2. String lookup (the same `field__lookup` grammar your
//    URL parser uses, but inside Rust). Suffix decides the operator
//    and value-shape; bare key is exact-eq. Field name is validated
//    at `.compile()`.
Post::objects()
    .filter("status", "published")                 // exact-eq
    .filter("title__icontains", "rust")            // ILIKE %rust%
    .filter("views__gt", 100_i64);

// 3. Explicit operator (legacy 3-arg shape — when you want to pass
//    an Op directly without parsing a suffix)
Post::objects().filter_op("author_id", Op::Eq, SqlValue::I64(42));

// 4. Typed columns (compile-time field check; preferred in app code)
Post::objects().where_(Post::author_id.eq(42));
```

**Convención:** tipado en código de aplicación, forma de string en código de admin / CRUD genérico, `filter_op` solo cuando ya has calculado un `Op` (p. ej. de un parser de peticiones), query HTTP para la superficie de API pública. El ordenamiento, las actualizaciones, las expresiones, las relaciones y los agregados siguen la misma división; [Variantes estricta y flexible](#variantes-estricta-y-flexible) tiene la tabla.

### Sufijos de lookup soportados

| Sufijo | Operador SQL | Forma del valor | Notas |
|---|---|---|---|
| *(ninguno)* / `__exact` | `=` | escalar | la clave simple es exact-eq |
| `__ne` | `<>` | escalar | |
| `__gt` / `__gte` / `__lt` / `__lte` | `>` `>=` `<` `<=` | escalar | |
| `__contains` | `LIKE` | string | envuelve el valor como `%v%`; sensible a mayúsculas en todos (MySQL `COLLATE utf8mb4_bin`, SQLite `GLOB`) |
| `__icontains` | `ILIKE` | string | envuelve el valor como `%v%`; emulado en MySQL vía `LOWER()` |
| `__startswith` | `LIKE` | string | envuelve como `v%` |
| `__istartswith` | `ILIKE` | string | envuelve como `v%` |
| `__endswith` | `LIKE` | string | envuelve como `%v` |
| `__iendswith` | `ILIKE` | string | envuelve como `%v` |
| `__iexact` | `ILIKE` | string | sin envoltura de comodines — coincidencia exacta insensible a mayúsculas |
| `__in` | `IN (…)` | `SqlValue::List` | rechaza valores que no son listas |
| `__isnull` | `IS NULL` / `IS NOT NULL` | `bool` | `true` → IS NULL, `false` → IS NOT NULL |
| `__between` / `__range` | `BETWEEN … AND …` | `SqlValue::List` de 2 elementos | inclusivo en ambos extremos |
| `__regex` / `__iregex` | PG `~` / `~*`, MySQL/SQLite `REGEXP` | string | flag de mayúsculas inline `(?i)` / `(?-i)` en MySQL/SQLite; SQLite necesita una función de usuario `regexp` |

> **Los metacaracteres de LIKE se escapan.** `__contains` / `__startswith` / `__endswith` (y sus variantes `i`) tratan el valor como una subcadena **literal** — un `%` o `_` en él coincide consigo mismo, no como comodín. El framework los escapa y emite `ESCAPE '!'`, respetado en los tres dialectos. Para un patrón crudo donde tú colocas tus `%` / `_`, usa `__like` / `__ilike`, que vinculan el valor literalmente.

**Los errores se exponen en `.compile()`, no en el momento de la llamada a `.filter()`** — los desajustes de forma de valor (p. ej. `__in` con un escalar, `__isnull` con un no-bool, `__between` con la aridad equivocada) y los sufijos desconocidos (`status__nope`) devuelven `QueryError::UnknownLookup` / `QueryError::InvalidLookupValue` desde `.compile()` para que la cadena fluida se mantenga limpia de tipos. Las claves que cruzan relaciones (`author__name__icontains`) funcionan en el camino de SELECT: `compile()` añade por ti los JOIN de la cadena de FK. Los caminos de update, delete y agregación no las soportan y devuelven un error.

Cada llamada de filtro se une con AND a cualquier anterior; mezcla la forma de string, `filter_op` y `where_` libremente en el mismo queryset.

---

## Consultas acotadas por tenant

En una app multi-tenant, ejecuta cada consulta contra la conexión del tenant actual en lugar del pool compartido. Toma una conexión por petición y pásala a `fetch_on` (que acepta cualquier executor de base de datos) en lugar de `fetch` (que siempre usa `&pool`).

```rust
use rustango::sql::sqlx::Sqlite;
use rustango::tenancy::extractors::Tenant;

async fn handler(t: Tenant<Sqlite>) -> Result<usize, Box<dyn std::error::Error>> {
    // One connection from the tenant's own pool; it takes every `_on` call.
    // It runs outside any `atomic` block on the pool (`atomic_requests`):
    // to join the block, pass `t.pool()` itself, or on Postgres `t.conn()`.
    let mut conn = t.pool().acquire().await?;
    let posts = Post::objects().fetch_on(&mut conn).await?;
    Ok(posts.len())
}
```

Los tenants en modo esquema comparten la base de datos del registro, así que pasar el
`&PgPool` del registro daría en el esquema equivocado sin avisar.

`t.pool()` es el pool propio del tenant en ambos modos: un pool limitado al esquema
del tenant en modo esquema, la base de datos del tenant en modo base de datos
(SQLite, MySQL o Postgres). Todos los métodos de pool funcionan sobre él, escrituras
incluidas. Un handler que solo usa el pool debería tomar `TenantScope`, que no
retiene ninguna conexión hasta la primera consulta. Una conexión de
`t.pool().acquire()` retiene una conexión y acepta cualquier método `_on`, fuera
de cualquier bloque `atomic` del pool.

Por ejemplo `post.insert(t.pool())` y `Post::objects().count(t.pool())`;
el ejemplo `sqlite_tenant_demo` hace exactamente eso.

## Una conexión por petición

Cada `fetch(&pool)` toma su propia conexión. Para ejecutar las consultas de un
handler sobre una sola, tómala con `let mut conn = pool.acquire().await?;` (un
`PoolConn`) y pasa `&mut conn` a los métodos `_on`, p. ej.
`Post::objects().fetch_on(&mut conn)`. Funciona en los tres backends.
`conn.begin()` abre un `PoolTx` sobre la misma conexión.

Los métodos `_on` son `fetch_on`, `first_on`, `count_on`, `exists_on`,
`fetch_paginated_on`, `in_bulk_on`, `explain_on`, `delete_on` en un queryset,
`execute_on` en `update()`, `ForeignKey::get_on`, `annotate_count_children_on`,
`fetch_aggregate_on`, y `fetch_on` en `values()`, `values_list()`, `values_list_flat()`
(más `first_on`) y `aggregate()`. Aceptan cualquier `SqlExecutor`: `&mut PoolConn`,
`&mut PoolTx`, `&Pool`, o en Postgres cualquier executor sqlx (`&PgPool`,
`&mut PgConnection`, `t.conn()`).

El executor es siempre el último argumento: `qs.explain_on(options, &mut conn)`. `fetch_with_prefetch_related_on(qs, "tags", &mut conn)` es la forma con executor de `fetch_with_prefetch_related`.

Una conexión vuelve al pool con cualquier estado de sesión que le hayas fijado
(`SET …`, `@vars` de MySQL, `PRAGMA` de SQLite); el siguiente que la toma lo
hereda, y en un pool de registro puede ser la petición de otro tenant. Tras un
cambio así llama a `conn.close_on_drop()`, para que la conexión se cierre en
lugar de reutilizarse.

Mientras tengas un `PoolConn`, pásalo a todas las consultas: un método `&Pool`
en el mismo handler toma una segunda conexión. Con `max_connections` peticiones
así a la vez, cada una tiene una y espera otra, y todas agotan el tiempo de
espera. Suelta la conexión antes de llamar a código que recibe `&Pool`.

### Tablas temporales

Un modelo marcado con `#[rustango(temporary, table = "tmp_…")]` es una tabla que vive en una sola conexión. Carga en ella claves o una importación y únela con tablas reales en SQL, en vez de enviar una lista `IN` larga. Abre una `TempConn` sobre una conexión propia (`let mut t = TempConn::open(pool.acquire().await?).await?;`), llama a `t.create::<ImportRow>().await?`, llénala con `ImportRow::bulk_insert_on(&rows, &mut t)` o directamente desde una consulta con `QuerySet::<ImportRow>::insert_from(&["id", "sku"], source).execute_on(&mut t)` (un `INSERT … SELECT`; `source` es un `values_list(...).compile()?` en el mismo orden, y `execute(&pool)` hace lo mismo entre tablas reales) y consúltala con cualquier método `_on` sobre `&mut t`: `where_in_subquery("sku", QuerySet::<ImportRow>::new().values_list_flat("sku").compile()?)`, `where_not_exists` o un `Join` sobre `ImportRow::SCHEMA`. `t.finish().await?` borra las tablas y devuelve la conexión limpia.

La tabla solo existe en esa conexión. Una consulta que la nombra en otro sitio (`&pool`, otra conexión, una transacción) se rechaza antes de enviarse, con `ExecError::TempTable(TempTableError::OnWrongConnection)`. En PostgreSQL una `TempConn` es una sola transacción y sus tablas son `ON COMMIT DROP`, así que es segura detrás de PgBouncer en modo transacción; las escrituras en tablas reales hechas sobre ella se confirman en `finish()`. MySQL y SQLite mantienen las tablas durante la conexión, y `finish()` las borra. Si se descarta sin `finish()`, revierte o borra sus tablas en una tarea de fondo, y cierra la conexión si eso falla.

Límites: las migraciones, el admin y el registro de modelos nunca ven un modelo temporal, y solo él puede usar el prefijo `tmp_`. Sus claves foráneas son columnas simples sin restricción: síguelas con un `Join`, no con un lookup ni `select_related`. `open` se rechaza dentro de un bloque `atomic` sobre el mismo pool. PostgreSQL y MySQL rechazan un modelo temporal con el nombre de una tabla real de la base de datos (`TempTableError::ShadowsTable`); SQLite mantiene ambas separadas. MySQL no puede nombrar una tabla temporal dos veces en una sentencia (auto-join o subconsulta sobre la tabla leída): eso es `TempTableError::Reopened`. Los logins de tenants en modo esquema en PostgreSQL no pueden crear tablas temporales (`NotPermitted`). Cada creación supone trabajo de catálogo en PostgreSQL: usa una `TempConn` por petición, no una por consulta, llama a `t.analyze::<ImportRow>()` tras una carga grande y limita el espacio temporal con `temp_file_limit`. Para un anti-join usa `where_not_exists`, no `NOT IN`, que no encuentra nada en cuanto la lista contiene un NULL.

---

## Señales

Ejecuta un callback cuando algo ocurre — las señales. Hay dos registros independientes: uno para escrituras de modelo, otro para peticiones HTTP.

### Ciclo de vida del modelo

Dispara un hook antes o después de que un modelo se guarde o elimine: `pre_save`, `post_save`, `pre_delete`, `post_delete`. Registra uno con `connect_post_save::<Post, _, _>(...)`.

Guardar no las envía: ninguna escritura del ORM dispara estas señales, así que llama tú a `send_post_save(&post, PostSaveContext { created })` (y las demás) después de escribir.

```rust
use rustango::orm::signals::{connect_post_save, PostSaveContext};

connect_post_save::<Post, _, _>(|post, ctx| async move {
    if ctx.created {
        tracing::info!("new post #{}", post.id.get().copied().unwrap_or(0));
    }
});
```

Se requiere `T: Clone + 'static` (el dispatcher entrega a cada receptor un clon `Arc<T>`). Los receptores se ejecutan secuencialmente en orden de registro. Desconecta vía el `ReceiverId` devuelto por `connect_*`. Los cuatro tipos de señal + sus formas de contexto están documentados inline en `rustango::orm::signals`.

### Ciclo de vida de la petición

Dispara un hook alrededor de cada petición HTTP: `request_started`, `request_finished`, `got_request_exception`. Añade el middleware `RequestSignalsLayer` a tu router, luego conecta callbacks. Útil para tracing, auditoría, métricas en tiempo de petición y reporte de errores.

```rust
use axum::Router;
use rustango::orm::signals::request::{
    connect_request_started, connect_request_finished, RequestSignalsLayer,
};

connect_request_started(|ctx| Box::pin(async move {
    tracing::info!(method = %ctx.method, path = %ctx.path, "started");
}));
connect_request_finished(|ctx| Box::pin(async move {
    metrics::histogram!("http_request_ms").record(ctx.elapsed_ms);
}));

let app: Router = Router::new()
    .route("/", get(home))
    .layer(RequestSignalsLayer::new());  // outermost — sees request first / response last
```

| Señal | Campos de contexto |
|---|---|
| `request_started` | `method`, `path`, `query` |
| `request_finished` | `method`, `path`, `status`, `elapsed_ms` |
| `got_request_exception` | `method`, `path`, `error` |

Los receptores se ejecutan secuencialmente en orden de registro; envuelve un cuerpo en `tokio::spawn` para fanout paralelo o aislamiento de panics. Los registros de petición y de modelo son independientes — conectar / desconectar / limpiar uno no toca el otro.

---

## Consejos de rendimiento

Una lista de verificación rápida para mantener las consultas veloces a medida que los datos crecen:

- **Usa siempre índices para las columnas de `WHERE` y `ORDER BY`.** Decláralos vía `#[rustango(index)]` para que estén en las migraciones.
- **`select_related` para mostrar FK en listas** — elimina el N+1 en las vistas de admin/lista.
- **`.limit()` / `fetch_paginated_on` en lugar de cargarlo todo** — nunca cargues tablas enteras.
- **Paginación con cursor para tablas enormes** — se salta el `COUNT(*)` por página.
- **`bulk_insert_on` o `bulk_upsert` para lotes** — un solo viaje de ida y vuelta en lugar de N.
- **`upsert_on` para importaciones idempotentes** — `ON CONFLICT` es más rápido que SELECT-luego-INSERT.
- **`transaction_pool` / `atomic` para escrituras relacionadas** — reduce la sobrecarga de commit y mantiene la consistencia.
- **Cachea lecturas calientes** con `cache::get_or_set` — invalida tú mismo tras la escritura (ninguna escritura del ORM dispara los handlers `connect_post_save`; ver [Señales](#señales)).

---

## Ver también

- [Models](models.md) — declarar un modelo: tipos de campo, primary keys, cada atributo (el complemento de esta guía de consultas).
- [Serializers](serializers.md) — dar forma a las filas del modelo como JSON.
- [ViewSets](viewsets.md) — convertir un modelo en una API CRUD JSON.
- [The admin](admin.md) — una UI auto-generada sobre los mismos modelos.
- [`manage` CLI](manage.md) — `makemigrations` / `migrate` para cambios de schema.
