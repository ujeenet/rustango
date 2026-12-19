# Motor de migraciones v2: todas las operaciones

Una migración v2 es un archivo JSON en `<app>/migrations/` (o `migrations/`). `make` escribe las operaciones de esquema por ti.
Las operaciones de datos, de SQL crudo, de adopt y de rename-table las escribes a mano, en un archivo nuevo, y luego ejecutas `check`. Esta página lista
cada operación que puede contener un archivo, con sus campos y un ejemplo. Para los verbos consulta [el motor v2](migrations-v2.md).

## El archivo y el sobre de la operación

```json
{"engine": 2, "format": 1, "id": "0003_add_slug", "app": "blog", "target": "tenant",
 "parents": ["0002_fields"], "phase": "expand",
 "operations": [ ... ]}
```

| Campo | Significado |
|---|---|
| `engine`, `format` | `2` y `1`; `format` es `2` en un archivo con un `move_table` o un checkpoint ubicado. Un `format` mayor se rechaza con "upgrade rustango". |
| `id` | `<NNNN>_<slug>`: cuatro o más dígitos y luego un slug en minúsculas de como máximo 50 bytes. Debe ser igual al nombre del archivo sin `.json`. El slug nunca es `auto`. |
| `app` | La etiqueta de la app: una por carpeta, y cada etiqueta en una carpeta. |
| `target` | `tenant` (por defecto), `registry`, `every_database` o `database`. Ver [el motor v2](migrations-v2.md). Un archivo `database` nombra además `"database"`. |
| `parents` | El archivo anterior de esta app. Un leaf por app: dos leaves son `MV2-E007` (`make --merge`). |
| `depends_on` | Archivos de otras apps que este necesita antes, como `"app:id"`. |
| `phase` | `expand` (por defecto) o `contract`. Los archivos contract contienen los drops. |
| `offline` | `true` permite que una operación de datos por lotes y una operación contract compartan archivo. |
| `requires` | Con tenancy: `"registry:<app>:<id>"` en un archivo tenant, `"tenants:<app>:<id>"` en un archivo de registro (un `<id>` suelto también vale). El archivo espera a que esa migración se haya ejecutado allí. |
| `tx` | `"none"` ejecuta cada operación en su propia transacción; por defecto PostgreSQL y SQLite agrupan las operaciones de esquema consecutivas. |
| `allow` | Como el `allow` de una operación, para todas las operaciones del archivo. |
| `operations` | Las operaciones, en orden. |

Los números de un archivo son enteros. Escribe un decimal como cadena.

Toda operación lleva `"op"` y `"v"`, 1 salvo que ubique una tabla (`schema`, `move_table`): entonces 2. Un `v` mayor se rechaza con "upgrade rustango". Dos claves opcionales sirven en cualquier
operación. `allow` es `[{"code": "MV2-E028", "reason": "..."}]` y silencia esa comprobación para la operación; `MV2-W010` (un
movimiento por lotes se ejecuta en línea) también lo admite. `tx`: `"autocommit"` (solo en `raw_sql`) ejecuta la operación fuera de una transacción;
`"own"` la saca de la transacción que compartiría con sus vecinas. Las operaciones de datos siempre se ejecutan en una
transacción. El `restore` de un borrado es `"shape_only"` (por defecto) o `"archive"`.

Los nombres tienen como máximo 63 bytes. El `{"scope": ...}` de una tabla debe ser igual al `target` del archivo.

Una columna es un objeto con `column`, `ty` y `nullable`, y opcionalmente las claves de la tabla siguiente. Los tokens
de tipo son `i16`, `i32`, `i64`, `f32`, `f64`, `bool`, `string`, `datetime`, `date`, `time`, `uuid`, `json`,
`decimal` (o `decimal(P,S)`, a partir de `max_digits` / `decimal_places`) y `binary`, más los exclusivos de PostgreSQL.

| Clave de columna | Significado |
|---|---|
| `max_length` | Longitud `VARCHAR(n)` para `string`. |
| `primary_key`, `auto` | La clave primaria; `auto` es la clave entera generada. Solo la clave primaria puede ser `auto`. |
| `default` | Texto SQL tras `DEFAULT`, escrito tal cual en todos los backends. |
| `portable_default` | `now`, `true`, `false`, `empty_object` o `empty_array`: cada backend lo escribe a su manera. Nunca junto a `default`. |
| `generated_as`, `comment` | Una expresión de columna generada; un comentario de columna. |
| `case_insensitive`, `sealed` | Texto sin distinguir mayúsculas; una columna sellada (sealed), que los pasos de datos nunca escriben en crudo. |
| `fk` | Solo en los campos de `create_table`: `{"name", "to", "on", "on_delete", "to_ty"}`, ver claves foráneas más abajo. |

## Tablas

### create_table

```json
{"op": "create_table", "v": 1,
 "table": {"name": "gift_card", "scope": "tenant", "comment": "Prepaid cards",
  "fields": [
   {"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
   {"column": "code", "ty": "string", "max_length": 40, "nullable": false},
   {"column": "balance_cents", "ty": "i64", "nullable": false, "default": "0"},
   {"column": "customer", "ty": "i64", "nullable": true,
    "fk": {"name": "gift_card_customer_fkey", "to": "customer", "on": "id", "on_delete": "set_null"}}]},
 "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true},
             {"name": "gift_card_customer_idx", "columns": ["customer"]}],
 "checks": [{"name": "gift_card_balance_ok", "column": "balance_cents", "min": 0}]}
```

`"schema": "data_warehouse"` junto a `name` pone la tabla en otra base de datos (Postgres: un esquema) por su nombre lógico; ver [tablas en otra base de datos](migrations-v2.md#tablas-en-otra-base-de-datos). `indexes` y `checks` usan las mismas formas que `add_index` y `add_check` más abajo. Una FK necesita un índice cuyas
primeras columnas sean las de la FK (`MV2-E012`). Revertir borra la tabla con sus filas.

### drop_table

```json
{"op": "drop_table", "v": 1, "table": "product_image",
 "was": {"name": "product_image", "scope": "tenant",
  "columns": [{"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
              {"column": "product", "ty": "i64", "nullable": false},
              {"column": "url", "ty": "string", "max_length": 255, "nullable": false}],
  "fks": [{"name": "product_image_product_fkey", "columns": ["product"], "to": "product", "on": ["id"]}],
  "pg_pkey": "product_image_pkey", "pg_sequence": "product_image_id_seq"}}
```

`was` debe ser igual a la tabla tal como la construyeron los archivos anteriores, hasta los nombres de clave y de secuencia de PostgreSQL, así que deja que
`make` escriba esta operación (quita el modelo, ejecuta `make`) y no copies nada a mano. Ninguna FK debe seguir apuntando a la tabla
(bórrala antes). Revertir la recrea vacía y necesita `--accept-data-loss`.

### rename_table

```json
{"op": "rename_table", "v": 1, "from": "coupon", "to": "discount"}
```

Cuando una tabla se va y llega otra con una columna en común, `make` se niega hasta que digas qué es: `make --rename
coupon:discount` escribe esta operación y conserva las filas, `--no-rename` escribe `drop_table` y `create_table`. Las FK
que apuntan a la tabla la siguen. En PostgreSQL se renombra la secuencia propia; las restricciones de clave primaria,
unique, check y FK conservan sus nombres antiguos, y `make` también los conserva.

### move_table

```json
{"op": "move_table", "v": 2, "table": "facts", "from": null, "to": "data_warehouse"}
```

Mueve una tabla entre esquemas lógicos; `null` es la base propia del tenant. `from` debe ser donde está la tabla. Las filas, claves, índices y FK la acompañan. MySQL ejecuta `RENAME TABLE` (como unidad propia, así que una ejecución cortada se reanuda por sonda); Postgres ejecuta `ALTER TABLE … SET SCHEMA`. SQLite la rechaza (`MV2-E035`). Es una operación de contract, como un renombrado, y la reversión intercambia `from` y `to`. Antes de ejecutarla se revisa el esquema destino por nombres que la tabla trae (`MV2-E037`), y una tabla MySQL con triggers se rechaza: bórralos, muévela y créalos de nuevo.

### alter_table_comment

```json
{"op": "alter_table_comment", "v": 1, "table": "gift_card", "from": "Prepaid cards", "to": null}
```

`from` debe ser el comentario actual (`null` si no hay).

## Columnas

### add_column

```json
{"op": "add_column", "v": 1, "table": "product",
 "column": {"column": "price_cents", "ty": "i64", "nullable": false}, "fill": "0"}
```

Una columna NOT NULL en una tabla existente necesita un `default` o un `fill` (`MV2-E011`). `fill` es un valor SQL que se escribe
en las filas existentes, y no queda ningún valor por defecto. La columna no puede ser clave primaria ni `auto`, y no puede
llevar un `fk`: añade la columna, un índice sobre ella y luego `add_fk`.

### drop_column

```json
{"op": "drop_column", "v": 1, "table": "customer", "column": "full_name",
 "was": {"column": "full_name", "ty": "string", "max_length": 200, "nullable": false},
 "restore": "archive"}
```

`was` debe ser igual a la columna en el estado. Borra antes su FK. No se puede borrar una columna de clave primaria. `restore`
es `"archive"` o se omite. Con `"archive"` la ejecución hacia delante copia la clave y los valores a una tabla llamada
`__rustango_archive_<hash>`, y la reversión vuelve a añadir la columna y la rellena, incluso para una columna NOT NULL sin
valor por defecto. Un archivo de más de 256 MiB necesita `apply --accept-archive-size`. El archivo necesita una clave primaria de una sola columna.
`make` no escribe `restore`: añádelo a mano.

### rename_column

```json
{"op": "rename_column", "v": 1, "table": "product", "from": "title", "to": "name"}
```

`make` lo escribe cuando pasas `--rename product.title:name`. Un CHECK que nombra la columna lo bloquea
(`MV2-E3959`): escribe `drop_check` antes y `add_check` con el texto nuevo después.

### alter_column

```json
{"op": "alter_column", "v": 1, "table": "orders", "column": "total",
 "changes": {"ty": {"from": "f64", "to": "decimal"}}}
```

`changes` contiene cualquiera de `ty`, `nullable`, `default`, `portable_default`, `max_length`, `comment`,
`case_insensitive` y `sealed`, cada uno como `{"from": ..., "to": ...}`. Cada `from` debe coincidir con el estado. Cambiar
`primary_key`, `auto` o `generated_as` no está admitido, y un cambio de tipo bajo una FK se rechaza
(`MV2-E3780`): borra la FK antes y añádela después. `using` y `using_down` no están habilitados.

## Índices y checks

### add_index

```json
{"op": "add_index", "v": 1, "table": "post", "name": "post_title_trgm", "columns": ["title"],
 "method": "gin", "skipped_on": ["mysql", "sqlite"]}
```

Las claves del índice van junto a `op` y `table`: `name`, `columns` y, opcionalmente, `unique`, `method` (por defecto
`btree`), `where` (un índice parcial), `include`, `constraint` (una restricción UNIQUE, no solo un índice),
`skipped_on` y `concurrently`. `skipped_on` lista los backends que no pueden construir el índice; el render, la sonda y el drift
lo omiten allí, y un backend que no puede construirlo sin estar listado es un error. En PostgreSQL un índice sobre una
tabla existente se construye `CONCURRENTLY` salvo que escribas `"concurrently": false`.

### drop_index

```json
{"op": "drop_index", "v": 1, "table": "product_image", "name": "product_image_product_idx",
 "was": {"name": "product_image_product_idx", "columns": ["product"]}}
```

`was` es el índice tal como está. Un índice que es el único que cubre una FK no se puede borrar: borra antes la
FK. `concurrently` funciona como en `add_index`.

### rename_index

```json
{"op": "rename_index", "v": 1, "table": "post", "from": "post_title_idx", "to": "post_name_idx"}
```

### add_check

```json
{"op": "add_check", "v": 1, "table": "stock_level", "name": "stock_qty_nonneg", "expr": "qty >= 0"}
```

O bien `expr` (SQL, ejecutado tal cual en todos los backends) o `column` con `min` y/o `max` (enteros, entrecomillados por
backend). En SQLite un check se añade reconstruyendo la tabla.

### drop_check

```json
{"op": "drop_check", "v": 1, "table": "stock_level", "name": "stock_qty_nonneg", "was": "qty >= 0"}
```

`was` es la cadena SQL, o `{"column": "qty", "min": 0}` para un rango.

## Claves foráneas

Una FK es `{"name", "to", "on", "on_delete", "to_ty"}`: `to` y `on` son la tabla destino y su columna primaria o única;
`on_delete` es `no_action` (por defecto), `restrict`, `cascade`, `set_null` o `set_default`; `to_ty` es
el tipo de la columna destino, necesario solo cuando el destino es una tabla del framework. Una tabla de tenant no puede apuntar a una
tabla del registro (`MV2-E030`). En PostgreSQL, añadir una FK a una tabla existente se ejecuta primero como `NOT VALID` y luego la
valida en su propio paso; en SQLite se reconstruye la tabla.

### add_fk

```json
{"op": "add_fk", "v": 1, "table": "product", "column": "supplier",
 "fk": {"name": "product_supplier_fkey", "to": "supplier", "on": "id"}}
```

La columna y un índice que empiece por ella deben existir. El destino de la FK debe ser una clave primaria o única del mismo
tipo.

### drop_fk

```json
{"op": "drop_fk", "v": 1, "table": "product", "column": "supplier",
 "was": {"name": "product_supplier_fkey", "to": "supplier", "on": "id"}}
```

### add_composite_fk y drop_composite_fk

```json
{"op": "add_composite_fk", "v": 1, "table": "line",
 "fk": {"name": "line_parent_fkey", "columns": ["pa", "pb"], "to": "parent", "on": ["a", "b"]}}
```

`drop_composite_fk` toma `table` y `was`, el mismo objeto. Revertir un `drop_table` de una tabla con una FK
compuesta no está habilitado.

## Operaciones de SQL

### raw_sql

```json
{"op": "raw_sql", "v": 1, "id": "stock_totals_view",
 "up":   {"any": "CREATE VIEW stock_totals AS SELECT product, SUM(qty) AS total_qty FROM stock_level GROUP BY product"},
 "down": {"any": "DROP VIEW stock_totals"},
 "state": [],
 "tx": "autocommit",
 "probe": {"sql": {
   "postgres": "SELECT 1 FROM pg_views WHERE viewname = 'stock_totals'",
   "mysql": "SELECT 1 FROM information_schema.views WHERE table_schema = DATABASE() AND table_name = 'stock_totals'",
   "sqlite": "SELECT 1 FROM sqlite_master WHERE type = 'view' AND name = 'stock_totals'"}}}
```

| Clave | Significado |
|---|---|
| `id` | Un nombre para la operación. |
| `up`, `down` | Una sentencia por backend: `postgres`, `mysql`, `sqlite` o `any`. Un texto es una cadena, o una lista de líneas unidas con saltos de línea. Un backend con `null` o sin entrada no ejecuta nada. La reversión ejecuta `down`; si falta un `down` para algún backend donde corrió `up`, la reversión se bloquea. |
| `state` | Obligatorio. Las operaciones de esquema que realiza el SQL (`add_index`, `create_table`, ...), para que el replay y `check --drift` las conozcan. `[]` cuando el SQL no cambia ninguna tabla, columna, índice, check ni FK. La reversión las invierte. |
| `tx` | `"autocommit"` ejecuta la sentencia fuera de la transacción de la migración. |
| `probe` | Obligatorio con `tx: "autocommit"`. Ver abajo. |

Cada operación es una sentencia: un `;` dentro de comillas, comentarios, cuerpos `$$` y el cuerpo `BEGIN ... END` de un
trigger (SQLite, MySQL) no cuenta. `PRAGMA` se rechaza, salvo `PRAGMA defer_foreign_keys` de SQLite en una transacción.
En una transacción se rechazan `BEGIN`, `COMMIT`, `ROLLBACK`, `SET` y `USE`; lo que termina con la unidad está
permitido: `SET LOCAL`, `SET CONSTRAINTS` y `SET TRANSACTION` de PostgreSQL, variables de usuario de MySQL (`SET @x`) y
tablas temporales. En MySQL se rechaza todo lo demás que MySQL confirma por sí mismo (`CREATE`, `ALTER`, `DROP`, ...):
márcalas `autocommit`. El SQL de un archivo de tenant no puede nombrar otro esquema (`MV2-E031`).

**Qué significa una sonda.** Una sentencia autocommit confirma por sí sola, así que una ejecución que muere en ese momento deja la
base de datos en un estado desconocido. En la siguiente ejecución el motor pregunta a la sonda si el efecto de la sentencia está presente:

- `{"sql": {...}}`: tu consulta, una por backend. **Si vuelve una fila, está hecho**; si no vuelve ninguna, la sentencia no
  ocurrió, así que se ejecuta de nuevo. (El motor cuenta las filas de tu consulta como una subconsulta.)
- `{"idempotent": true}`: la sentencia se puede ejecutar dos veces sin problema, así que simplemente se ejecuta de nuevo.
- `"state"`: compara la base de datos con las operaciones de `state`. Todas presentes significa hecho, ninguna presente significa ejecutar de nuevo,
  una mezcla se rechaza con la lista de diferencias. Necesita un `state` no vacío.

`tx: "autocommit"` pertenece a la operación, no a un backend, así que se aplica en cada backend para el que la operación tiene SQL, y
cada uno necesita una sonda: escribe la sonda `sql` para todos, o usa `idempotent` o `state`. Sin ella
la operación no se puede renderizar, con `MV2-E019`.

### state_only

```json
{"op": "state_only", "v": 1, "reason": "the index was built by hand on every server",
 "ops": [{"op": "add_index", "v": 1, "table": "post", "name": "post_slug_idx", "columns": ["slug"]}]}
```

Registra operaciones de esquema en el estado y no ejecuta SQL. Las `ops` son solo operaciones de esquema (ni `raw_sql` ni `state_only`).
La base de datos ya debe coincidir, o `check --drift` lo informa. La reversión tampoco ejecuta nada.

## Operaciones de datos

### data_sql

```json
{"op": "data_sql", "v": 1, "id": "fill_slug_v1",
 "tables": {"read": ["post"], "write": ["post.slug"]},
 "up": {"any": "UPDATE {{t:post}} SET {{c:slug}} = LOWER({{c:title}}) WHERE {{c:slug}} IS NULL AND {{batch_range}}"},
 "down": {"any": "UPDATE {{t:post}} SET {{c:slug}} = NULL"},
 "batch": {"table": "post", "key": "id", "size": 1000}}
```

| Clave | Significado |
|---|---|
| `id` | El nombre del paso. |
| `tables` | `read` y `write` (`table` o `table.column`). El SQL solo puede nombrar estas. |
| `up` | Una sentencia por backend, o `any`. `{{t:table}}` y `{{c:column}}` son nombres entrecomillados comprobados contra `tables`; `{{?}}` es el siguiente valor de `binds`. |
| `binds`, `down_binds` | `[{"ty": "string", "value": "x"}]`: los valores de `{{?}}`, tipados con un token de tipo de columna. |
| `down` | SQL como `up`, `{"noop": "<why>"}` o `{"irreversible": "<why>"}`. Un `noop` pasa `check` solo cuando el mismo archivo crea la tabla o columna que escribe la operación; si no, `MV2-E028`. |
| `batch` | `{"table", "key", "size"}`, más `sleep_ms` y `max_batches_per_run` opcionales. La sentencia debe contener `{{batch_range}}` donde se eligen las filas. Las reglas de `key` están en la página de [pasos de datos](migrations-v2-data-steps.md). |
| `restores` | Entradas (`table`, `table.column`) que `down` devuelve, de modo que un drop posterior de ellas se revierta sin `--accept-data-loss`. |
| `on_fresh` | `"run"` (por defecto) o `"skip"`. |

### data_rust

```json
{"op": "data_rust", "v": 1, "id": "recompute_totals_v1",
 "tables": {"read": ["orders", "order_line"], "write": ["orders.total"]},
 "down": "rust",
 "batch": {"table": "orders", "key": "id", "size": 10},
 "undo": true}
```

Las mismas claves que `data_sql` sin `up`, `binds` ni `down_binds`: el código es el `#[data_step]` con este `id`,
`down` es `"rust"`, `{"noop": ...}` o `{"irreversible": ...}`, y `undo` registra los cambios para la reversión. Ver
[pasos de datos en Rust](migrations-v2-data-steps.md).

## Operaciones de adopt

### adopt_table

```json
{"op": "adopt_table", "v": 1,
 "table": {"name": "gift_card", "scope": "tenant",
  "fields": [{"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
             {"column": "code", "ty": "string", "max_length": 40, "nullable": false}]},
 "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true, "constraint": true}]}
```

Las mismas claves que `create_table`. Si la tabla existe, se comprueba contra esta definición y no se ejecuta DDL; si
no existe, se crea. Ver [adoptar una tabla creada a mano](migrations-v2-adopt.md).

### adopt_column

```json
{"op": "adopt_column", "v": 1, "table": "customer",
 "column": {"column": "phone", "ty": "string", "max_length": 30, "nullable": true},
 "indexes": [{"name": "customer_phone_idx", "columns": ["phone"]}]}
```

Lo mismo para una columna y los índices sobre ella: cada uno se comprueba si existe y se crea si falta. La columna
no puede llevar un `fk`; añade uno con `add_fk`.

## Operaciones del framework y de extensiones

### create_extension

```json
{"op": "create_extension", "v": 1, "name": "citext", "skipped_on": ["mysql", "sqlite"]}
```

Solo PostgreSQL: en otro backend necesita `skipped_on`, o ese backend falla con `MV2-E010`. Ejecuta
`CREATE EXTENSION IF NOT EXISTS`. Con tenancy la extensión vive en el esquema `extensions`, así que no escribas
`schema`. Una reversión más allá de ella se bloquea. `make` escribe una para `citext` en un archivo `every_database`
cuando una columna sin distinción de mayúsculas la necesita por primera vez. `check --drift` informa de una extensión
del estado que falta en PostgreSQL. Con tenants en modo esquema, un `create_extension` en un archivo `tenant` la
instalaría en el esquema del primer tenant: `migrate` y el alta de un tenant lo rechazan mientras la extensión no esté
ya en `extensions`. Declárala en un archivo `every_database`.

### extern_table

```json
{"op": "extern_table", "v": 1, "table": "rustango_user", "owner": "system",
 "columns": [{"name": "id", "ty": "i64", "unique": true}]}
```

Declara una tabla que esta cadena no posee, para que una FK pueda apuntar a ella y `data_sql` pueda nombrarla. `columns` lista las
columnas que usas (`unique: true` cuando una FK la apunta) y `unique_sets` lista claves únicas de varias columnas. `owner` es
`system` para las tablas del framework, que `make` declara por ti. Un archivo puede escribir filas de una tabla así, pero no
crearla, alterarla, borrarla ni renombrarla (`MV2-E034`).

¿Necesitas más tarde otra columna de la misma tabla? Escribe un segundo `extern_table` solo con esa columna; `make` hace lo mismo.
Solo añade. Si da otro tipo a una columna conocida, u otro `schema` u `owner` a la tabla, el archivo se rechaza.

## Operaciones no habilitadas

`alter_check`, `rename_constraint`, `add_exclusion`, `drop_exclusion`, `create_m2m`, `drop_m2m` y `verify` están
nombradas en el formato pero hoy se rechazan (`MV2-E004`), y también `verify` en una operación de datos. Una tabla intermedia muchos-a-muchos es un
`create_table` normal. Un checkpoint de squash o de adopt lo escriben `squash` y `adopt`; no escribas uno a mano.
