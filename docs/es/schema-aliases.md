# Alias de esquema

Un modelo puede vivir en una base de datos (MySQL) o un esquema (Postgres) junto a la propia del tenant. Márcalo con `#[rustango(schema = "…")]`. Con `[tenancy.schema_aliases]` el nombre es lógico: cada tenant lo resuelve a su propio nombre físico.

Más información:

- Permisos, logins, purga y la sección "Cambiar la regla": [bases de datos de tenants](tenant-databases.md).
- Nombres de esquema o de base leídos de datos guardados: [nombres desde datos guardados](tenant-databases.md#nombres-desde-datos-guardados).
- Migraciones: [motor v2](migrations-v2.md#tablas-en-otra-base-de-datos) y [motor v1](migrations.md#tablas-en-otra-base-de-datos).
- El atributo del modelo: [modelos](models.md#tablas-en-otra-base-de-datos).

## Nombres por tenant: `[tenancy.schema_aliases]`

Cuando cada tenant tiene sus propias hermanas (`app_<hex>_web` junto a
`app_<hex>_dw`), haz de `schema` un nombre lógico y da la regla que convierte
el nombre de la base de datos de un tenant en el físico:

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>app_[0-9a-f]{12})_web$'
no_tenant = "error"            # o "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"
```

```rust
#[derive(Model)]
#[rustango(table = "facts", schema = "data_warehouse")]   // gestionada: las migraciones la crean
pub struct Fact { /* … */ }
```

La regla se compara con la base de datos en la que está la conexión de la
consulta (modo esquema de Postgres: el esquema del tenant). El tenant
`app_0123456789ab_web` lee `app_0123456789ab_dw`.`facts`; otro tenant lee la
suya. Los querysets, `select_related`, los filtros de relación, las
inserciones, actualizaciones, borrados, escrituras masivas, los ViewSets, el
admin y los permisos lo resuelven, y también las transacciones y conexiones
tomadas de un pool de tenant, `with_tenant` / `for_each_tenant`, los jobs y el
planificador (el contexto del job lleva el tenant). Los nombres se resuelven
una vez por nombre de base de datos y se guardan en caché.

- `no_tenant`: una base de datos con la que el patrón no coincide (el
  registro, el pool propio de una herramienta) recibe un error en cualquier
  consulta con alias con `"error"`, y el nombre lógico con `"logical"`. El
  arranque rechaza un registro cuyo nombre de base de datos coincide con el
  patrón.
- El patrón cubre el nombre entero: `app_0123456789ab_web_old` no coincide
  con el patrón de arriba, con o sin `^` y `$`.
- Una plantilla con capturas debe usar cada captura con nombre del patrón,
  para que dos tenants nunca reciban un mismo nombre. Una plantilla sin
  captura es un nombre que comparten todos los tenants. Se rechaza un tenant
  cuyo nombre deja vacía una captura.
- Ningún nombre compartido, y con `no_tenant = "logical"` ninguna clave del
  mapa, puede coincidir con el patrón: la base de datos propia de un tenant
  podría llamarse así.
- Un nombre de tabla toma un solo esquema: dos modelos sobre una tabla con
  valores de `schema` distintos se rechazan al arrancar y en los comandos de
  migración.
- Se comprueba al arrancar (`Cli::with_settings`, o
  `rustango::tenancy::install_schema_aliases` con una `SchemaAliasRule` en
  código): el patrón compila, cada `{name}` es una captura con nombre, las
  plantillas y los nombres lógicos son identificadores, y cada nombre lógico
  que usa un modelo está en el mapa. Los nombres generados se comprueban por
  tenant.
- La regla se instala una vez por proceso; una segunda instalación se
  rechaza. Cambiar la regla para tenants existentes no está soportado: el
  operador no debe hacerlo. La comprobación de reclamaciones rechaza una
  ejecución cuyos nombres difieren de los reclamados (ver
  [bases de tenant](tenant-databases.md#cambiar-la-regla)).
- Sin `[tenancy.schema_aliases]` nada cambia: `schema` es el nombre literal.
- SQL crudo y código fuera de un scope de tenant: ver
  [nombres en tu propio código](#nombres-en-tu-propio-código).
- **Los nombres compartidos** (una entrada del mapa sin captura) son una sola
  base de datos para todos los tenants: solo los modelos `managed = false`
  pueden estar ahí, los tenants leen las mismas filas y solo tienen `SELECT`.
- **Las tablas gestionadas** necesitan la regla: las migraciones las crean,
  modifican y eliminan en la base de datos física (ver
  [migraciones](migrations.md#tablas-en-otra-base-de-datos)). Sin regla, un
  modelo gestionado con `schema` se rechaza cuando se ejecutan las
  migraciones; márcalo como `managed = false`.
- **SQLite** no está soportado con una regla: una consulta con alias falla con
  un error claro.

## Nombres en tu propio código

- SQL crudo: `rustango::sql::tenant_schema("data_warehouse", &pool)` da el
  nombre físico para un pool, una transacción, `PoolConn`, `Tenant`,
  `TenantScope` o `SchemaNames`; `tenant_schema(…, &CurrentTask)` lee el tenant
  de la tarea; `tenant_schema_on(…, &mut conn)` pregunta a la conexión. Un
  `&mut PgConnection` crudo dentro de la petición de otro tenant toma los
  nombres de esa petición: usa `&mut TenantConn` o el pool del tenant.
- Un nombre leído de datos: `rustango::sql::tenant_schema_strict(name, &pool)`
  acepta una clave del mapa o una de las bases de datos propias del tenant y
  rechaza cualquier otro; `tenant_databases(&pool)` las lista (ver
  [nombres desde datos guardados](tenant-databases.md#nombres-desde-datos-guardados)).
- Código que ningún scope de tenant envuelve (una tarea de CLI, un test, una
  conexión que abriste tú): ejecútalo dentro de
  `rustango::sql::with_schema_names(names, fut)`. Con una regla, las
  conexiones simples y `CurrentTask` dentro de `fut` usan `names`.
- `rustango::sql::compile_with_names(names, || dialect.compile_select(&q))`
  compila una sentencia con `names`, para SQL que ejecutas tú.
- `tenant_schema` acepta cualquier `SchemaSource`: un pool, una transacción, un
  extractor de tenant, `SchemaNames` o `CurrentTask`. `source.own_name()` es el
  nombre de la base de datos propia del tenant (Postgres en modo schema: su
  schema), o `None` si la fuente no es de un tenant.
- `SchemaNames::mapped(tenant, [(logical, physical)])` construye nombres a
  mano; `names.physical(logical)` lee uno.
- Una regla construida en código:
  `SchemaAliasRule::new(pattern, NoTenant::Error, map)`, y luego
  `rustango::tenancy::install_schema_aliases(rule)` antes de la primera
  consulta.
- Cada rechazo es un `SchemaAliasError` tipado.

Límites:

- **Sin `truncate_cascade`.** `Model::truncate` vacía la tabla propia del
  modelo (un nombre compartido lo rechaza como cualquier escritura);
  `truncate_cascade` devuelve `ExecError::QualifiedTableUnsupported`, porque
  no encuentra las tablas que apuntan a una tabla de otra base de datos. En
  MySQL, `truncate_cascade` sobre una tabla de tenant también vacía
  sus tablas hijas en las bases de datos hermanas.
- Las tablas de unión M2M viven en la base de datos propia del tenant.
- El login de la conexión necesita derechos sobre la otra base de datos
  (MySQL: por ejemplo ``GRANT ALL ON `app\_0123456789ab\_dw`.*``, sobre ese
  nombre exacto).

## Errores

Cada rechazo es un `SchemaAliasError`. Es `#[non_exhaustive]`: termina un `match` con `_`. Los más comunes:

- `NoMatch` / `NoTenant` / `NoMapEntry`: el nombre de la base no coincide con el patrón, no se conoce ningún tenant y `no_tenant = "error"`, o el `map` no tiene el nombre lógico.
- `SharedReadOnly`: una escritura en un modelo con nombre compartido.
- `NotOwn`: el resolvedor estricto recibió un nombre que no es del tenant.
- `RuleChanged`: la regla ahora da otro nombre que el reclamado. Restaura la regla (ver [cambiar la regla](tenant-databases.md#cambiar-la-regla)).
- `AlreadyInstalled`: una segunda regla en el mismo proceso.
- `TwoSchemas`, `Collision`, `Reserved`, `BadSiblingName`, `EmptyCapture`: la regla o un modelo rompe una de las reglas anteriores.

## Deshacer

`rustango::migrate::downgrade_plan(&pool, dir, steps)` (motor v1; también `Builder::downgrade_plan`) devuelve el SQL que ejecutaría un retroceso, sin ejecutarlo. Las tablas con alias muestran los nombres físicos que resuelve esta base. Un retroceso borra tablas, nunca una base hermana. Para el motor v2 ver [retroceso](migrations-v2-rollback.md).
