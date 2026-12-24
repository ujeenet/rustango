# Modelos en tiempo de ejecución

> **Esta página está desactualizada.** El código está ahora en el crate `rustango-dynmodels`, y los ejemplos
> de abajo ya no compilan. Lee la [página en inglés](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md).

Algunas tablas solo se conocen mientras la app se ejecuta: entidades
propias de cada tenant, tablas de almacén, una base heredada.
`rustango::dynmodel` (feature `dyn_models`, incluida en `batteries`) les da
el mismo ORM, la misma sintaxis de consulta y los mismos endpoints REST que
un `#[derive(Model)]`, sin SQL escrito a mano.

## Leer una tabla

```rust,ignore
use rustango::dynmodel::{DynIdent, DynModel, ReflectOptions};

let table = DynIdent::new("orders")?;
let orders = DynModel::reflect(&table, &pool).await?;

// Code-only options: hide, skip, freeze or retype columns.
let orders = DynModel::reflect_with(
    &table,
    ReflectOptions::default()
        .secret(&["card_token"])
        .read_only(&["created_at"])
        .soft_delete("deleted_at"),
    &pool,
).await?;
```

Un modelo se construye en este orden y se detiene en el primer rechazo:

1. **Nombres, sin SQL.** Los nombres de tabla y columna deben ser
   identificadores simples de 63 bytes como máximo, sin `__` (`DynIdent`).
   Se rechazan las tablas del framework (`rustango_*`), temporales
   (`tmp_*`), de SQLite y de unión, y las de un modelo derivado (ASCII, sin
   distinguir mayúsculas).
2. **El catálogo real.** Cada tipo de columna pasa a un tipo de campo, con
   la misma tabla que `inspectdb`. Los tipos que el ORM no puede llevar
   (enums y dominios de PostgreSQL, `inet`, `SET` de MySQL, una columna de
   SQLite sin tipo) dan `UnsupportedType`, salvo que omita la columna con
   `skip`. Un `timestamp` de PostgreSQL se lee como UTC y es de solo
   lectura; los enteros sin signo de MySQL se leen en el tipo con signo más
   ancho.
3. **Una sola columna de clave primaria**, si no `NoSinglePrimaryKey`.
4. **Internado.** Cada forma distinta se vuelve un `&'static ModelSchema`
   que comparten todos los pools con esa forma. Las formas nuevas se
   detienen en un presupuesto de 16 MiB (`InternLimit`); las conocidas
   siguen sirviendo.

## Desde una spec

Una spec son datos: puede venir de las filas de un tenant. No tiene campo
de esquema, de borrado lógico ni de «no secreto»; eso lo decide el código.

```rust,ignore
use rustango::dynmodel::{DynColumn, DynIdent, DynModelSpec, DynType};

let spec: DynModelSpec = serde_json::from_str(r#"{
  "table": "ud_notes",
  "columns": [
    {"name": "id", "ty": "i64", "nullable": false, "primary_key": true},
    {"name": "body", "ty": "string", "nullable": true, "primary_key": false}
  ]
}"#)?;
let notes = DynModel::from_spec(&spec, ReflectOptions::default(), &pool).await?;
```

Cada columna de la spec se comprueba contra la tabla real: existe, su tipo
real puede contener el declarado, la nulabilidad coincide y la clave
declarada es la clave real (o una columna única NOT NULL). `secret: true`
oculta una columna; una spec no puede volver a mostrarla. Las columnas
reales que la spec no nombra quedan fuera.

## Consultar y escribir

```rust,ignore
let rows = orders
    .objects()
    .filter("status", "open")
    .filter("data__customer__tier__gte", 2_i64) // JSON key path
    .search(&["note"], "50%")                   // `%` matches itself
    .order_by_desc("id")
    .limit(20)
    .fetch(&pool)
    .await?;

let row = orders.insert(&serde_json::json!({"status": "open"}).as_object().unwrap(), &pool).await?;
orders.update(row.get("id").unwrap().as_i64().unwrap(), &patch, &pool).await?;
orders.delete(7_i64, &pool).await?;
```

- Los lookups son los de `QuerySet::filter`. Un filtro u orden simple en
  una columna JSON, binaria o propia de PostgreSQL da `NotFilterable`; las
  rutas de claves JSON funcionan.
- Las filas son `DynRow`, decodificadas de forma estricta: una celda que no
  se decodifica es un error, nunca `null`. Las columnas de credenciales
  quedan fuera, y no se filtran, buscan ni ordenan, salvo que llame a
  `.with_secrets()`.
- Las escrituras toman los valores JSON tal como llegan tipados (`""` sigue
  siendo una cadena vacía). Las columnas de solo lectura, generadas, de
  credenciales y de clave automática nunca se escriben; nombrar una es un
  error. Envíe un decimal con fracción como cadena (`"12.50"`).
- Las filas borradas lógicamente quedan ocultas. Solo `DynModel::delete(pk)`
  (y el DELETE de REST) marca la columna; `DynQuerySet::delete` borra de
  verdad las filas que coinciden, también en un modelo con borrado lógico.
- Cada llamada comprueba, antes de cualquier SQL, que el pool es aquel del
  que se leyó el modelo (`WrongTarget`). Las formas `_on` toman una
  transacción del pool o una conexión de tenant.

## Endpoints REST

Para una tabla que nombra su código, `viewset` da un `ViewSet` que solo se
monta en el pool del modelo y responde 500 a una celda inválida:

```rust,ignore
let api = orders.viewset(&["id", "status"])?.read_only().router("/api/orders", pool.clone());
```

Para tablas creadas mientras la app se ejecuta, un `DynRouter` resuelve el
nombre en cada petición:

```rust,ignore
use rustango::dynmodel::{DynRouter, DynSpecs, DynTables};

// Listed tables and columns only; a column added later is not served.
let tables = DynTables::allow(&[("orders", &["id", "status"])])?;
let api = DynRouter::new(tables).tenant_router("/api/data");

// Tables declared by spec rows, under a required prefix.
let specs = DynSpecs::new::<TableSpec>("ud_")?;
let api = DynRouter::new(specs).tenant_router("/api/custom");
```

- Una tabla rechazada, desconocida o inexistente recibe el mismo 404 que
  una ruta que nada sirve. Un nombre que la lista rechaza no lee el
  catálogo; una tabla inexistente se recuerda unos segundos.
- Lecturas y escrituras piden los codenames `{table}.view` / `add` /
  `change` / `delete`, salvo que la vista diga otra cosa
  (`DynView::permissions`, `public_reads`, `read_only`). Dé forma a cada
  vista con un hook: `DynTables::view(|v| v.filter_fields(&["status"]))`.
- El router comprueba al llamante antes del resolver; un llamante rechazado
  no lee el catálogo. Por defecto pide el codename de la acción (401 sin
  sesión, 403 sin codename). Las vistas con otros codenames usan
  `.access(DynAccess::SignedIn)`; las vistas `public_reads`, `.access(DynAccess::Public)`.
  `Public` ejecuta el resolver para cada llamante: ponga un límite de
  peticiones delante.
- Las vistas se guardan en caché por pool y tabla (`cache_cap`, 1024 por
  defecto). Tras un `ALTER TABLE`, llame a `DynRouter::invalidate` o suba
  la versión de la fila de spec; un error de una tabla cambiada (columna
  ausente, celda ilegible) también descarta la entrada. `invalidate` solo
  afecta a este proceso: otras réplicas ven una tabla nueva en 5 segundos
  como mucho.
- `TableSpec` es su propio modelo con los campos `name`, `spec` (JSON o
  texto) y `version`, e `impl DynSpecSource for TableSpec {}`.

## Multi-tenant

- **Modo base de datos**: el pool del tenant es su base de datos.
- **Modo esquema** (PostgreSQL): la tabla se lee en el esquema del tenant y
  cada sentencia lo nombra (`"tenant"."orders"`), así una tabla de tenant
  eliminada nunca cae en `public`.
- **Alias de esquema**: `ReflectOptions::in_schema("dw")` lee la tabla en el
  esquema lógico `dw`. Una entrada compartida es de solo lectura: marque
  cada columna como de solo lectura, si no `SharedSchemaWrite`. SQLite
  rechaza los alias.

Fuera de alcance: DDL, vistas, claves compuestas, rutas de relaciones,
`select_related` / `prefetch_related` y OpenAPI para estas tablas. Las
claves foráneas se muestran como ids.

## Referencia

**Features.** `dyn_models` (en `batteries`). `DynRouter`, `DynView`,
`DynTables`, `DynSpecs` y `DynModel::viewset` también necesitan `admin` o
`tenancy`; `DynRouter::tenant_router` y `DynView::owned_by` necesitan `tenancy`.

**`ReflectOptions`** (todas vacías por defecto; solo código, nunca desde datos
de la petición o del tenant):

| Método | Qué hace |
|---|---|
| `secret(&[..])` | Ocultar estas columnas como credenciales. |
| `not_secret(&[..])` | Servir estas columnas aunque sus nombres parezcan credenciales. |
| `skip(&[..])` | Dejar fuera estas columnas. |
| `read_only(&[..])` | No escribir nunca estas columnas. |
| `soft_delete(col)` | Las filas con este timestamp nullable fijado cuentan como borradas. |
| `ty(col, FieldType)` | Leer `col` con este tipo, cuando su tipo real puede contenerlo. |
| `in_schema(logical)` | Leer la tabla en un esquema lógico (alias de esquema). |

**Tipos de spec** (`DynType`, en snake case en JSON): `i16`, `i32`, `i64`,
`f32`, `f64`, `bool`, `string`, `date_time`, `date`, `time`, `uuid`, `json`,
`decimal`, `binary`. Una `DynColumn` tiene `nullable`, `primary_key`,
`max_length` y `secret`.

**`DynQuerySet`**: `filter`, `exclude`, `filter_op`, `where_raw`, `search`,
`order_by_asc`, `order_by_desc`, `limit`, `offset`, `with_secrets`, y luego
`fetch`, `first`, `count`, `exists` o `delete` (cada uno con una forma `_on`).
`DynModel` añade `get`, `insert`, `update` y `delete` por clave.

**`DynView`** (se construye con `DynView::new(&model, &fields)`):

| Método | Por defecto | Qué hace |
|---|---|---|
| `filter_fields`, `search_fields`, `ordering_fields` | ninguno | Filtros de query string, `?search=`, `?ordering=`. |
| `filter_json_paths(&[(path, JsonAs)])` | ninguno | Rutas de claves JSON abiertas a la query string. |
| `permissions(ViewSetPerms)` | `{table}.view` / `add` / `change` / `delete` | Codenames por acción. |
| `read_only()` | escrituras permitidas | Solo GET. |
| `public_reads()` | las lecturas necesitan `view` | Lecturas sin codename. Una vista con una acción sin codename no se monta (`Undecided`) salvo que sea `read_only()` con `public_reads()`. |
| `owned_by(OwnedBy)` | ninguno | Limitar las filas a su dueño (`tenancy`). |
| `with_version(n)` | `0` | Una versión nueva vuelve a montar la vista. |

**`DynRouter`**: `new(resolver)`, `access(DynAccess)` (por defecto `Codenames`; `SignedIn`, `Public`), `cache_cap(n)` (1024 vistas por defecto, sale
la usada hace más tiempo), `invalidate(&pool, table)`, `router(prefix, pool)`,
`tenant_router(prefix)`. Una tabla ausente se recuerda 5 segundos.
`DynTables::allow`, `all_columns` (cada columna que no es credencial, también las
nuevas) y `view(hook)`; `DynSpecs::new::<S>(prefix)`, `options(..)` y `view(hook)`.
`DynSpecSource` lee los campos `name`, `spec` y `version`; sobrescribe
`NAME_FIELD`, `SPEC_FIELD` o `VERSION_FIELD` para otros nombres.

**Errores** (`DynModelError`, `#[non_exhaustive]`):

| Variante | Cuándo |
|---|---|
| `InvalidName` | Un nombre de tabla, columna o prefijo que no es un identificador simple. |
| `NotFound` | No hay tal tabla en este pool. |
| `RegisteredTable` / `ReservedTable` | Una tabla de un modelo derivado, o una tabla del framework, temporal o de SQLite. |
| `UnsupportedType` | Un tipo de columna que ningún tipo de campo lleva; usa `skip`. |
| `NoSinglePrimaryKey` | No hay clave primaria de una sola columna. |
| `SpecMismatch { column, why }` | Una columna de la spec o una opción que no coincide con la columna real (`why` es un `SpecMismatchKind`: `Missing`, `Duplicate`, `Type`, `Nullable`, `PrimaryKey`, `MaxLength`, `Spec`, `SoftDelete`). |
| `UnknownField` | Un campo que el modelo no tiene. |
| `InternLimit` | El presupuesto de 16 MiB para formas nuevas está gastado. |
| `NotFilterable` | Un filtro u orden simple sobre una columna JSON, binaria o solo de PostgreSQL. |
| `WrongTarget` | El pool no es aquel del que se leyó el modelo. |
| `UntaggedTenantPool` | Un pool de tenant en modo esquema que no nombra su esquema. |
| `CredentialField` | Una vista o escritura que nombra una columna de credenciales. |
| `SharedSchemaWrite` | Un modelo escribible en un alias de esquema compartido. |
| `JsonPath` | Una ruta de claves JSON no válida. |
| `Undecided` | Una vista con una acción sin codename que no es pública. |
| `SearchOnDelete` | `delete` sobre un query set que usa `search`. |
| `Catalog`, `Form`, `SchemaAlias`, `Query`, `Exec` | Falló la lectura del catálogo, un valor escrito, el mapa de alias, la consulta o el SQL. |

Por REST, una tabla rechazada o desconocida es el mismo 404 que una ruta que
nada sirve, y una celda que no se decodifica es un 500, ambos en el
[formato de error](api-conventions.md) de la app.

**Backends.**

- PostgreSQL: tenants en modo esquema; `timestamp` se lee como UTC y es de solo
  lectura; los enums, dominios e `inet` no se admiten.
- MySQL: tenants en modo base de datos; los enteros sin signo se leen en el
  siguiente tipo con signo más ancho; `SET` no se admite.
- SQLite: una columna sin tipo no se admite; los alias de esquema se rechazan.
