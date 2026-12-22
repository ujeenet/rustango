# Motor de migraciones v2: pasos de datos en Rust

Un paso de datos mueve o corrige filas dentro de una migración. Usa `data_sql` cuando basta una sentencia SQL. Usa un paso en Rust
(`data_rust`) cuando necesites código: dividir un nombre, llamar a una función, leer una tabla para escribir otra.

Un paso se ejecuta en la propia transacción de la migración, sobre las definiciones de tabla tal como estaban en ese archivo, no sobre tus
modelos actuales. Consulta [el motor v2](migrations-v2.md) para los verbos y
[la referencia de operaciones](migrations-v2-operations.md) para las demás operaciones.

## Escribir un paso

```sh
manage dbmigrate make --app customers --data-rust split_full_name \
  --tables customer --write customer.first_name,customer.last_name
```

`--tables` es la lista de lectura y `--write` la de escritura (`table`, o `table.column`). `make` escribe tres
cosas:

- el archivo de migración `NNNN_split_full_name.json`, con una operación `data_rust`;
- el esqueleto del paso `data_steps/split_full_name.rs`, con una prueba, y `pub mod split_full_name;` en
  `data_steps/mod.rs`. La carpeta `data_steps/` está en la raíz del proyecto, junto a las carpetas de las apps;
- una petición, una vez por proyecto, de compilar esa carpeta desde la raíz de tu crate: `mod data_steps;`
  (o `#[path = "../data_steps/mod.rs"] mod data_steps;` cuando la carpeta está junto a `src/`).
  Imprime esta línea cada vez, aunque ya la hayas añadido.

La operación en el archivo:

```json
{"op": "data_rust", "v": 1, "id": "split_full_name_v1",
 "tables": {"read": ["customer"], "write": ["customer.first_name", "customer.last_name"]},
 "down": "rust"}
```

| Campo | Significado |
|---|---|
| `id` | El nombre del paso, emparejado con el `#[data_step]` de abajo. Único por app. Cámbialo (`_v2`) si el comportamiento es nuevo. |
| `tables` | `read` y `write`. Un paso solo puede tocar las tablas listadas aquí; una entrada de escritura es también una lectura. |
| `down` | `"rust"` ejecuta el `down` del paso; o `{"noop": "<why>"}`; o `{"irreversible": "<why>"}`. |
| `batch` | Ejecutar en lotes, ver abajo. |
| `undo` | `true` registra lo que cambia el paso, para que la reversión pueda deshacerlo, ver abajo. |
| `restores` | Entradas `table` o `table.column` que el `down` de este paso devuelve, de modo que revertir un drop posterior de ellas no necesite `--accept-data-loss`. |
| `on_fresh` | `"run"` (por defecto) o `"skip"`: dejar el paso fuera de una instalación en una base de datos vacía. |

En una base de datos vacía el motor construye el esquema final de una vez y ejecuta después los pasos con `on_fresh: "run"`.
Si un archivo posterior cambia una tabla que usa el paso, o la cadena contiene una operación `raw_sql` o `create_extension`, ejecuta
los archivos uno por uno en su lugar.

Un `down` con `{"noop": ...}` pasa `check` solo cuando el archivo también crea lo que escribe el paso (la inversa
lo borra); si no, da un `down` real, o silencia `MV2-E028` con una entrada `allow` que tenga un motivo.

## El paso

```rust
use rustango::core::SqlValue;
use rustango::migrate::v2::{Batch, StepCtx, StepResult};

#[rustango::data_step(app = "customers", id = "split_full_name_v1")]
impl SplitFullName {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let rows = ctx.table("customer")?.query().order_by("id", false).fetch(ctx).await?;
        for row in rows {
            let id = row.key("id").expect("id");
            let full = match row.get("full_name") {
                Some(SqlValue::String(s)) => s.clone(),
                _ => String::new(),
            };
            let (first, last) = match full.trim().split_once(' ') {
                Some((f, l)) => (f.to_owned(), l.trim().to_owned()),
                None => (full.trim().to_owned(), String::new()),
            };
            ctx.table("customer")?
                .query()
                .filter_eq("id", id)
                .update(ctx, &[("first_name", first.into()), ("last_name", last.into())])
                .await?;
        }
        Ok(batch.done())
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        ctx.table("customer")?
            .query()
            .update(ctx, &[("first_name", String::new().into()), ("last_name", String::new().into())])
            .await?;
        Ok(batch.done())
    }
}
```

`#[data_step(app, id)]` va sobre `impl Name`, declara `pub struct Name;` por ti y registra el paso. `up` es
obligatorio, `down` es opcional. El paso debe estar compilado en el binario que ejecuta `dbmigrate`; si no lo está,
`apply` y `check` se detienen con `MV2-E029` y nombran ids parecidos. Dos pasos con el mismo `(app, id)` se rechazan.

Conviene saber:

- **`ctx.table("name")`** da la tabla tal como estaba en esta operación. Rechaza una tabla fuera de `tables`, y una
  que no esté en el estado en esta operación (`check` informa de una entrada así en `tables` como `MV2-E027`).
- **Los nombres de columna son los nombres reales de columna.** Un campo `ForeignKey<Customer>` llamado `customer` es la columna
  `customer`, no `customer_id`.
- **Leer:** `.query()` y luego `filter_eq`, `filter_ne`, `filter_gt`, `filter_lt`, `filter_lte`, `filter_in`,
  `filter_is_null`, `order_by(column, desc)`, `limit(n)` (los filtros se combinan con AND), y después `fetch(ctx)`,
  `count(ctx)` o `exists(ctx)`. `fetch` devuelve `HistRow`s: `get(column)`, `key(column)`, `iter()`. Una celda que
  no se lee como el tipo de su columna es un error, nunca `NULL`.
- **Escribir:** `update(ctx, &[(column, value)])` y `delete(ctx)` sobre una consulta; `insert`, `insert_ignore`,
  `upsert(ctx, &[conflict columns], row)` e `insert_many` sobre la tabla. Un `update` de `table.column` necesita esa
  entrada (o la `table` entera) en `write`; `insert` y `delete` necesitan la tabla entera. Las columnas generadas y selladas (sealed)
  rechazan escrituras.
- **Los valores son `SqlValue`s y solo se ensanchan:** `I16` en una columna `i32` o `i64`, `F32` en `f64`, y `Null`
  en una columna nullable. Todo lo demás (un `F64` en un `decimal`, un `I64` en un `i32`) se rechaza:
  convierte antes (por ejemplo con `Decimal::from_f64`).
- **Claves automáticas:** deja fuera de un insert una clave entera automática. Para escribir una, llama a `.reset_sequence()` en la tabla;
  en PostgreSQL la secuencia pasa entonces por delante de ella al final de la unidad. Una clave uuid automática recibe un uuid v7.
- **Sin pools.** Cualquier llamada que tome el `Pool` de tu app (el `save()` de un modelo, un queryset) falla dentro de un paso con
  "a migration data step cannot use a pool"; el paso lee y escribe solo a través de `ctx`.
- **Una sentencia fallida envenena la unidad.** Si una sentencia falla y el paso sigue, la unidad se revierte de todos modos.
  Para recuperarte a propósito, ejecuta la sentencia arriesgada dentro de `ctx.savepoint(...)`, que toma un closure
  que devuelve un future en caja: un error dentro revierte al savepoint y la unidad continúa.
- **Un pánico** revierte la unidad y deja la migración reanudable.

### `ctx.raw`

`ctx.raw(template, binds, columns)` ejecuta una sentencia SQL con los mismos marcadores que `data_sql`: `{{t:table}}`,
`{{c:column}}` (o `{{c:table.column}}`) y `{{?}}` para el siguiente valor de `binds`. Con `columns:
Some(("table", &["a", "b"]))` devuelve las filas, decodificadas como esas columnas de esa tabla; con `None` no devuelve
nada. Rechaza:

- un nombre fuera de `tables`, y una sentencia que escribe (tras `UPDATE`, `INTO` o `DELETE FROM`) una tabla que
  `write` no tiene;
- más de una sentencia, y `PRAGMA` (salvo `PRAGMA defer_foreign_keys` de SQLite);
- `BEGIN`, `COMMIT`, `ROLLBACK`, `START TRANSACTION`, `USE` y cualquier `SET` que sobreviviría a la unidad o en MySQL la
  confirmaría. Lo que termina con la unidad se ejecuta: `SET LOCAL`, `SET CONSTRAINTS` y `SET TRANSACTION` de
  PostgreSQL, variables de usuario de MySQL (`SET @x`) y tablas temporales;
- en MySQL, una sentencia que empieza como DDL (`CREATE`, `ALTER`, `DROP`, `RENAME`, `TRUNCATE`, `GRANT`, ...),
  porque MySQL la confirma por su cuenta. Escríbela como operación `raw_sql` con `"tx": "autocommit"` y una sonda.

## Lotes

Sin `batch`, `up` se ejecuta una vez sobre toda la tabla, en una transacción, y devuelve `batch.done()`. Un movimiento largo
necesita lotes: añade un `batch` a la operación.

```json
{"op": "data_rust", "v": 1, "id": "restock_v1",
 "tables": {"read": ["stock_level"], "write": ["stock_level.qty"]},
 "down": "rust",
 "batch": {"table": "stock_level", "key": "id", "size": 10}}
```

Un movimiento por lotes se ejecuta mientras corre `apply` (o mientras arranca el servidor), y la app espera hasta que termina:
`check` avisa con `MV2-W010`, y con `MV2-W011` por encima del límite de filas de movimiento largo. Silencia W010 con una entrada `allow`
en la operación cuando eso sea lo que quieres.

`key` es una columna de una tabla de `tables`: NOT NULL, única por sí sola (la clave primaria, o un índice único no
parcial), de tipo `i16`, `i32`, `i64`, `string` o `uuid`. `size` es al menos 1. Una clave compuesta se rechaza. Dos
ajustes opcionales no cambian el resultado: `sleep_ms` hace una pausa entre lotes, y `max_batches_per_run` detiene
un `apply` de la línea de comandos tras ese número de lotes (la siguiente ejecución reanuda; el arranque y las ejecuciones embebidas lo ignoran, así
`/ready` nunca se abre con un movimiento a medias). `apply --max-duration <secs>` también se detiene entre lotes.

Cada lote es su propia transacción, y la clave que alcanzó se guarda en la misma. El runner llama a `up` una y otra vez:
lee las filas por encima de `batch.lo()`, como mucho `batch.size()` de ellas, en orden de clave; cámbialas; devuelve
`batch.advance_to(last_key)`. `advance_to(None)` (sin filas) significa terminado. Una clave que no avanza es un error.

```rust
#[rustango::data_step(app = "inventory", id = "restock_v1")]
impl Restock {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let mut q = ctx.table("stock_level")?.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q.limit(i64::try_from(batch.size()).unwrap_or(i64::MAX)).fetch(ctx).await?;
        let mut last = None;
        for r in rows {
            let id = r.key("id").expect("id");
            let qty = match r.get("qty") { Some(SqlValue::I32(n)) => *n, _ => 0 };
            ctx.table("stock_level")?
                .query()
                .filter_eq("id", id.clone())
                .update(ctx, &[("qty", SqlValue::I32(qty + 5))])
                .await?;
            last = Some(id);
        }
        Ok(batch.advance_to(last))
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        // A down batch covers the keys above `lo` (all, if `None`) up to and including `hi`.
        let mut q = ctx.table("stock_level")?.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q.filter_lte("id", batch.hi().expect("a down batch has hi").clone()).fetch(ctx).await?;
        for r in rows {
            let id = r.key("id").expect("id");
            let qty = match r.get("qty") { Some(SqlValue::I32(n)) => *n, _ => 0 };
            ctx.table("stock_level")?
                .query()
                .filter_eq("id", id)
                .update(ctx, &[("qty", SqlValue::I32(qty - 5))])
                .await?;
        }
        Ok(batch.done())
    }
}
```

Al bajar, el runner recorre desde arriba el rango de claves que cubrió la ejecución hacia delante, en porciones de `size`. Tu `down`
deshace solo las claves en `(lo, hi]` y devuelve `batch.done()`; el runner lo llama para la siguiente porción. Un `down`
por lotes que ignora `hi` recorre las mismas filas en cada porción.

## Undo

Pon `"undo": true` y el paso puede registrar lo que cambia. En la reversión el runner devuelve los valores antiguos, y
el `down` propio del paso no se ejecuta (mantén `"down": "rust"` y deja que `down` devuelva `batch.done()`).

```rust
let old = o.get("total").cloned().unwrap_or(SqlValue::Null);
ctx.undo()?
    .update("orders", "id", id.clone(), "total", old, SqlValue::Decimal(total))
    .await?;
ctx.table("orders")?.query().filter_eq("id", id).update(ctx, &[("total", SqlValue::Decimal(total))]).await?;
```

`ctx.undo()` falla si la operación no pone `undo`.

- `undo.insert(table, key_column, key)`: la reversión borra esa fila.
- `undo.update(table, key_column, key, column, old, new)`: la reversión devuelve el valor antiguo, salvo que el valor ya
  no sea `new` (alguien lo editó entretanto); en ese caso la fila se omite. Los valores se comparan como la columna los
  guarda, en todos los tipos: un `Decimal` leído con otra escala (MySQL, SQLite) o una hora recortada a microsegundos
  sigue siendo `new`.
- `undo.delete(table, key_column, &row)`: pasa la fila que leíste antes de borrar; la reversión la vuelve a insertar, salvo que
  ya haya vuelto una fila con esa clave.

`undo` es solo para `data_rust`; una operación `data_sql` con `undo` se rechaza.

## Caídas, reintentos y reanudación

- Una ejecución cortada (corte de luz, `kill -9`) deja la migración en `running`; `status` muestra `[~]`. El siguiente `apply`
  reanuda. Un paso por lotes continúa por encima de la clave guardada, así que ningún lote se hace dos veces. Un paso sin lotes se ejecutó en una
  transacción, así que no se conservó nada de él y empieza de nuevo. Escribe los pasos de modo que repetir un lote
  sea seguro de todos modos: un timeout de bloqueo o un deadlock (y en SQLite, una base de datos ocupada) revierte el lote y lo ejecuta
  de nuevo, hasta cinco veces con una pausa creciente.
- Un paso que devuelve un error detiene `apply` con ese error y deja la migración en `[!]` o `[~]` en `status`.
  Corrige el código y vuelve a ejecutar `apply`.
- El ledger guarda un hash del código fuente del bloque `impl` de cada paso. Si cambias el código de un paso que está
  aplicado, `apply` solo avisa. Si cambias uno parcial o fallido, `apply` lo rechaza (`MV2-E032`): lee el
  cambio y luego ejecuta `apply --accept-step-change <step id> --reason "<why>"`. Las funciones auxiliares que llama el paso no forman parte del
  hash.
- `apply --plan` imprime solo el nombre de la migración para un paso en Rust: sin SQL, porque decide el código. Un movimiento
  por lotes recibe además una línea con la tabla, la clave, el tamaño del lote y una estimación de filas (marcada `MV2-W011` por encima del
  límite de movimiento largo).

## Probar un paso

`make --data-rust` escribe esta prueba junto al paso:

```rust
#[tokio::test]
async fn down_restores_what_up_changed() {
    let Ok(url) = rustango::env::database_url_from_env() else { return };
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("./migrations");
    let step = rustango::migrate::v2::testing::at_url(&url, &dir, "customers", "split_full_name_v1")
        .await
        .unwrap();
    step.assert_prefix_down().await.unwrap();
}
```

`testing::at_url` crea una base de datos propia de la prueba en el servidor de `DATABASE_URL` (un archivo temporal en
SQLite; el login necesita `CREATE DATABASE`), construye las tablas tal como están justo antes del paso, también tras un
squash, y enlaza el paso registrado. La base desaparece al terminar la prueba, así que varias pruebas comparten una URL,
también en paralelo. `testing::at(&pool, ...)` hace lo mismo sobre un pool que le das, que debe ser una base vacía.

| Método | Qué hace |
|---|---|
| `pool()` | El pool de la base de datos: siémbrala con filas antes del paso y léelas después. |
| `up()` / `down()` | Ejecutan el paso una vez, como una transacción que confirma, con un lote de tabla completa (ver abajo). |
| `dump()` | Todas las filas de las tablas de `tables`, en orden de clave. |
| `assert_prefix_down()` | `up` y luego `down` deja las tablas de `tables` como estaban. |
| `assert_resume_equals_full()` | Una ejecución cortada antes de su commit y luego repetida termina donde termina una ejecución completa. |

La prueba generada empieza con tablas vacías, así que no demuestra nada hasta que insertes filas con `step.pool()` antes.

Un paso sin lotes, y cualquier paso ejecutado por estos ayudantes, recibe un lote de tabla completa: `lo()` es `None` y `size()` es
`u64::MAX`. Limita `size()` antes de convertirlo en un `LIMIT`, como hace el ejemplo por lotes; un simple `size() as i64`
es negativo.
