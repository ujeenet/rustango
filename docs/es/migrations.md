# Migraciones y el motor de migraciones

> **Motor v1.** Esta página trata el motor de migraciones v1, que usan los proyectos MariaDB y los que aún no
> han cambiado. Un proyecto creado con `cargo rustango new` empieza en el [motor v2](migrations-v2.md) (`manage dbmigrate`).

> **¿Pasar al motor v2?** Vea [Pasar del motor v1 al v2](migrations-v2-switch.md).

> **Congelado para 1.x.** El motor v1 solo recibe correcciones de errores. Las funciones nuevas llegan al
> [motor v2](migrations-v2.md). Los proyectos MariaDB siguen en el motor v1, porque el motor v2 no admite MariaDB.

**Rustango** incluye un motor de migraciones dirigido por los modelos: editas tus
modelos, ejecutas `makemigrations` para generar un archivo JSON versionado que
describe el cambio de esquema, y `migrate` para aplicarlo. Desde la **0.48** el
framework incluso migra **sus propias** tablas `rustango_*` a través del mismo
motor — sin DDL de arranque escrito a mano. Esta página explica las piezas
móviles que hacen que una actualización sea segura: las dos cadenas de
migración, la reconciliación de squash y el fake-initial protegido que permite
que una base de datos preexistente adopte el motor sin colisiones.

> **¿Nuevo en las migraciones?** Los verbos de la CLI del día a día —
> `makemigrations`, `migrate`, `migrate --squash`, `migrate --fake`,
> `downgrade`, `showmigrations` — se tratan comando por comando en la
> [guía de manage](manage.md#migraciones). Esta página es el modelo conceptual
> que hay detrás de ellos.

> **Fuente:** `rustango::migrate` (`runner`, `make`, `file`), la CLI en
> `rustango::manage::migrate` y `rustango::tenancy::migrate` — la reconciliación del runner vive en
> `migrate::runner::reconcile`.

---

## Dos cadenas de migración

Una migración pertenece a una de dos cadenas independientes, cada una con su
propia tabla de registro (la fila de nombres aplicados que el runner consulta
para omitir trabajo):

| Cadena | Qué gestiona | Tabla de registro |
|---|---|---|
| **Proyecto** | tus tablas `#[derive(Model)]`, en `migrations/` | `__rustango_migrations__` |
| **Sistema** | las tablas `rustango_*` propias del framework (`Org`, `User`, roles/permisos, agents, media, …), en `system/migrations/` | `__rustango_system_migrations__` |

La **cadena del sistema** es lo que hace que el esquema del framework sea
autodescriptivo. Sus archivos se generan a partir de los modelos compilados del
framework — y son **conscientes de `#[cfg(feature = …)]`**: una columna o tabla
protegida por una feature es eliminada por el compilador cuando la feature está
desactivada, de modo que activar una feature hace que `makemigrations` emita un
`AddColumn` / `CreateTable` y desactivarla emite un `DropColumn` / `DropTable`.
Un proyecto MariaDB generado por scaffolding (motor v1) incluye un `system/migrations/`
**vacío**; el primer `cargo run -- migrate` lo genera y aplica (consulta
[scaffolding](scaffolding.md)). En el motor v2 las tablas del framework van dentro del binario y esta carpeta queda vacía.

**Haz commit de `system/migrations/` y despliégalo junto al binario**, como
hace el `Dockerfile` generado. Los nombres regenerados dependen de las features
y de la versión, así que cuando la carpeta está vacía `migrate` ignora los
nombres del registro: crea las tablas y columnas del framework que le faltan a
la base de datos y luego registra la nueva cadena. Nunca elimina nada por esa
vía.

`migrate` aplica la cadena del sistema **antes** que las migraciones de tu
proyecto. En modo de tenancy, los dos ámbitos se solapan deliberadamente en las
tablas compartidas del framework, por lo que la cadena de ámbito de tenant es la
que se ejecuta; las tablas exclusivas del registro (`rustango_orgs`,
`rustango_operators`) no significan nada sin tenancy. Las aplicaciones sin
tenancy que usan un subsistema del framework (por ejemplo `media`) también
reciben la aplicación de la cadena del sistema.

---

## Reconciliación de squash — `Migration.replaces`

> **Solo base única.** El `migrate` multi-tenant (`Cli::tenancy()`) rechaza
> `--squash`.

Un **squash** colapsa una serie de migraciones en un único archivo
recién generado que recrea el mismo estado final — útil cuando una pila de
migraciones a medio terminar es más fácil de regenerar que de arreglar.

**Solo colapsa migraciones *pendientes*.** `migrate --squash` filtra el
directorio a los archivos que el registro no ha aplicado, así que todo lo que ya
se ejecutó en esta base de datos queda intacto; sin nada pendiente, no hace nada.
La palabra «histórico» confunde aquí — un squash es una herramienta de iteración
en desarrollo, para migraciones que todavía no has publicado.

El inconveniente: los `CREATE TABLE` del archivo generado seguirían colisionando
en cualquier base de datos que *ya* aplicó las migraciones que colapsó (el
checkout de un colega, staging, CI).

`migrate --squash` resuelve esto estampando la lista **`replaces`** del nuevo
archivo con los nombres que colapsó:

```jsonc
{
  "name": "0007_squashed_0001_0006",
  "replaces": ["0001_initial", "0002_add_status", "0003_add_slug", "…"],
  "forward": [ /* recreates the end state */ ]
}
```

Con `replaces` definido, el runner **reconcilia** el squash contra el estado
real de la base de datos en lugar de ejecutarlo a ciegas. La decisión es
automática y depende por completo de lo que ya esté presente:

| Estado de la base de datos | Qué hace el runner |
|---|---|
| nueva — sin historial, sin tablas | ejecuta el squash de verdad |
| todas las migraciones reemplazadas están en el registro | lo registra, marca como tombstone a las predecesoras, **sin DDL** |
| las tablas existen pero el registro no tiene historial | lo registra, **sin DDL** — el registro se alinea a posteriori con las tablas existentes |
| solo *algunas* de las filas/tablas reemplazadas presentes | **rechazado** — indica qué falta y te dice que lo resuelvas a mano |

El caso **parcial** es un error grave a propósito: ninguna elección automática
es segura ahí, así que el runner se detiene y reporta lo que encontró en lugar
de adivinar. Resuélvelo con `migrate --fake` (más abajo).

Las migraciones sustituidas por un squash aplicado cuentan como aplicadas, así
que puedes dejar los archivos colapsados en disco durante una o dos releases —
los despliegues que nunca las ejecutaron migran hacia adelante correctamente de
todos modos. Las migraciones ordinarias (que no son squash) no se ven afectadas:
una migración corriente cuya tabla ya existe sigue fallando ruidosamente, porque
eso es un conflicto real, no un historial equivalente conocido.

---

## El fake-initial protegido de reconciliación

Este es el mecanismo que permite que una base de datos **existente** adopte la
cadena del sistema sin problemas. Antes de la 0.51 el framework construía
algunas de sus tablas mediante DDL en crudo con `ensure_table` de forma
perezosa; esas tablas existen pero no están registradas en el registro
`__rustango_system_migrations__`, así que un nuevo `CREATE TABLE` de la nueva
migración de sistema colisionaría (`relation "rustango_media" already exists`,
MySQL 1050, …).

La cadena del sistema reconcilia esto por sí misma. Se inspecciona una migración
de **sistema** pendiente: las operaciones que componen *la creación de sus
tablas* — `CreateTable`, más `CreateIndex` / `CreateM2MTable` que apuntan a una
tabla que la misma migración crea — son el conjunto aceptado. Si **todas** las
tablas que crea ya existen, la migración se **registra en el registro sin
ejecutar ningún DDL**, y los datos existentes se dejan intactos. Si solo
*algunas* de sus tablas existen, la cadena crea únicamente las que faltan
(semántica `CREATE TABLE IF NOT EXISTS`) y deja las demás en paz.

Antes de registrar una migración sobre tablas existentes (aquí, y en un squash), el runner lee las columnas de cada tabla y las compara con el snapshot de la migración: cada columna debe estar, con el mismo tipo y la misma nulabilidad. Si no, `migrate` se detiene con `MigrateError::DefinitionMismatch`, que lista cada diferencia. Haz que las tablas coincidan, o ejecuta `migrate --fake` de la migración una vez que las hayas comprobado.

La protección es deliberadamente estrecha:

- **Limitada a la propia cadena del sistema del framework.** Las migraciones de
  usuario usan el runner corriente y nunca hacen auto-fake — el faking por
  existencia de tabla es opt-in solo para la ruta del sistema.
- **Cualquier cosa que no sea creación de tablas descalifica el faking** — un
  índice sobre una tabla preexistente, un alter / drop / operación de datos /
  callback recae en una ejecución real, así que nunca se omite trabajo genuino.
- **La existencia se pregunta únicamente al namespace actual** — `current_schema()`
  en Postgres, `DATABASE()` en MySQL, `sqlite_master` en SQLite — no a través del
  `search_path`, de modo que en la multi-tenancy de modo esquema una tabla con el
  mismo nombre en `public` no puede engañar a un tenant para que omita sus propias
  tablas.

El estado parcial de un squash sigue siendo rechazado (ver arriba); solo la
cadena del sistema del framework hace la reparación por partes de "crear las que
faltan".

---

## Reparar drift a mano — `migrate --fake`

> `--fake` y `--system` funcionan en cualquier build. `--all-tenants` requiere
> la feature `tenancy`.

Cuando la base de datos ya está en el estado objetivo pero el registro no lo
sabe (una BD configurada fuera de banda, un registro eliminado, una migración
parcialmente exitosa, un squash parcial rechazado), estampa una migración como
aplicada **sin ejecutar su SQL**:

```bash
cargo run -- migrate --fake 0004_add_indexes
cargo run -- migrate --fake 0001_rustango_registry_initial --system       # framework's own chain
cargo run -- migrate --fake 0001_rustango_registry_initial --all-tenants  # every active tenant
```

- `--system` estampa la cadena del sistema del framework
  (`system/migrations/` → `__rustango_system_migrations__`) en lugar de la de tu
  proyecto.
- `--all-tenants` propaga el sello a través de cada tenant activo, reportando
  cada uno y continuando tras los fallos — las tablas del framework viven por
  tenant, así que repararlas es un trabajo por tenant. Combínalo con `--system`
  para las tablas del framework en todos los tenants.

El nombre se valida primero contra el directorio de migraciones, así que un
error tipográfico no puede colar una fila falsa; el estampado es idempotente, y
la opción puede repetirse para reparar una serie de filas en un solo comando.

---

## Migraciones aplicadas a medias

Una migración puede fallar después de confirmar una parte: un archivo
`"atomic": false` confirma cada operación por separado en todos los backends, y
MySQL confirma en cada sentencia DDL. El error es
`MigrateError::PartiallyApplied`. El runner marca la migración como
inacabada (tabla `__rustango_migrations_unfinished`), y el siguiente `migrate`
la rechaza con `MigrateError::Unfinished` en lugar de repetir sus primeras
operaciones. Para recuperarla, termina el resto a mano (`sqlmigrate <name>` lo
muestra) y luego `migrate --fake <name>`, que la registra y borra la marca.
Para ejecutarla desde el principio, deshaz lo que hizo y borra su fila de esa
tabla.

## Revertir un borrado

`downgrade` y `migrate <target>` deshacen un `DropTable` o `DropColumn`
creando de nuevo la tabla o la columna, **vacía**: sus datos se pierden. Por
eso se niegan con `MigrateError::DataLoss`, nombrando cada tabla y columna, y no
ejecutan nada. Pasa `--accept-data-loss` (`downgrade --accept-data-loss`,
`migrate <target> --accept-data-loss`) o, en código,
`Builder::new().accept_data_loss(true)` para revertir igualmente.

## Eliminar una tabla a la que otras hacen referencia

En PostgreSQL, el motor v1 elimina una tabla con `CASCADE`. Una clave foránea de una de sus tablas hacia la tabla eliminada se quita sin aviso, y ninguna migración posterior la vuelve a crear. En MySQL la eliminación falla con un error. Use el [motor v2](migrations-v2.md), que rechaza la eliminación y nombra la clave foránea, o elimine primero esa clave foránea en una migración anterior.

## Señales de migrate

Los receptores `rustango::orm::signals::migrate::connect_pre_migrate` y
`connect_post_migrate` se ejecutan antes y después de una ejecución de migrate. Su
contexto lleva el `pool` de la ejecución y su slug `tenant`
(`None` para el registro o una ejecución de una sola base de datos). Una ejecución de
tenant envía la señal una vez por tenant con el pool de ese tenant, en todos los
backends, así que un receptor `post_migrate` puede sembrar datos en cada tenant.

Las señales son del motor v1, y un receptor no puede hacer fallar la ejecución. Para
un trabajo que cada tenant debe recibir, en los dos motores, usa
[`Cli::on_tenant_migrated`](tenancy.md#hacer-algo-después-de-migrar-un-tenant).

## Ejecutar desde el código

`migrate(&pool, dir)` aplica una carpeta desde el código. `rustango::migrate::Builder` ejecuta los mismos verbos con opciones.

- `Builder::new().ledger("__myapp_migrations__")` guarda los nombres aplicados de una app en su propia tabla, para que
  dos apps en una misma base no choquen.
- `.fake_initial(true)` registra sin ejecutarla una migración pendiente que solo crea tablas cuando todas ya existen.
  Es para un subsistema cuyas tablas creó una versión anterior fuera de las migraciones. Cualquier otra migración
  pendiente se ejecuta como siempre.
- `.accept_data_loss(true)` deja que `downgrade`, `migrate_to` y `unapply` recreen vacías las tablas y columnas eliminadas.
- `Builder::migrate_with_progress(&pool, dir, &observer)` llama al observador con un `MigrationEvent`: `Planned`, luego
  `Started` y `Finished` por migración, o `Failed`. `Finished` lleva un `Outcome` (`Ran`, `RanPartial`, `Faked`) y el
  tiempo que tardó. El observador es cualquier `Fn(MigrationEvent)` o un `MigrationObserver`. Se ejecuta mientras se
  tiene el bloqueo de migración, así que no debe bloquear: envía a un canal acotado que descarte cuando se llene. Nunca
  cambia lo que la ejecución aplica.

Los errores del motor v2 están en [Errores en el código](migrations-v2.md#errores-en-el-código).

## Tiempo de espera de bloqueo

Cada sentencia de una migración espera como máximo `[migrate] table_lock_timeout_secs` (5 s) un bloqueo que tiene otra sesión, por ejemplo una transacción abierta que leyó la tabla. Después la migración falla con `MigrateError::TableLocked`, que nombra la tabla; una migración atómica se revierte. Repítela cuando esa sesión termine, o sube el límite: `manage migrate --table-lock-timeout 30`, o en código `rustango::migrate::with_table_lock_timeout(TableLockTimeout::from_secs(30)?, migrate(&pool, dir))`. PostgreSQL usa `lock_timeout`, MySQL `lock_wait_timeout` e `innodb_lock_wait_timeout`; SQLite espera el busy timeout de su pool. Una operación de datos de una migración `"atomic": false` se ejecuta sin tiempo de espera de bloqueo en PostgreSQL: ese archivo sirve para `CREATE INDEX CONCURRENTLY`, que un límite dejaría INVALID. El ajuste admite de 1 a 2147483 segundos.

## Nombres de índices, CHECK y EXCLUDE

Dos modelos no pueden declarar un mismo nombre de índice, CHECK o EXCLUDE con definiciones distintas: `makemigrations` y `check` lo rechazan con `MigrateError::NameClash`, nombrando ambos modelos. Da otro `name` a uno de ellos.

## Una clave única nueva sobre filas duplicadas

Antes de que una migración añada un índice único o una columna única a una tabla existente, `migrate` comprueba que no haya dos filas que compartan la clave (las filas con un NULL en ella se ignoran). Si las hay, se detiene antes de cualquier DDL e imprime un `SELECT … GROUP BY … HAVING COUNT(*) > 1` que las lista. La comprobación recorre la tabla una vez por clave nueva, así que en una tabla grande cuesta un escaneo completo. Se omite tras un paso de datos en la misma migración, que puede ser el que elimina los duplicados, y para tablas o columnas que la propia migración crea o renombra.

---

## Tablas en otra base de datos

Un modelo gestionado con `#[rustango(schema = "data_warehouse")]` y una regla
`[tenancy.schema_aliases]` (ver [Modelos](models.md#nombres-por-tenant-tenancyschema_aliases)) se migra como cualquier
otro modelo. El archivo guarda el nombre **lógico**
(`"schema": "data_warehouse"` en la tabla), así que un solo archivo sirve a
cada tenant; el runner lo resuelve para la base de datos que migra.

- **Las ejecuciones por tenant crean las bases hermanas.** Antes de la
  ejecución de un tenant (`migrate`, `migrate-tenants`, `create-tenant`), el
  runner reclama los nombres del tenant en el registry, crea sus hermanas con
  `CREATE DATABASE IF NOT EXISTS` (Postgres: `CREATE SCHEMA IF NOT EXISTS`),
  fuera de toda transacción, y concede los permisos (ver
  [bases de tenant](tenant-databases.md#notas-sobre-mysql)). Una ejecución
  fuera de tenancy no crea nada: crea la base tú mismo.
- **El DDL se cualifica** con los nombres físicos: `CREATE TABLE`,
  `ALTER`, índices, `DROP` y FK en ambos sentidos. En MySQL, una FK desde
  una tabla hermana nombra su tabla padre en la base del tenant, porque
  MySQL buscaría si no en la hermana. Las FK se añaden cuando ya existen
  todas las tablas, como siempre.
- **Una tabla no se mueve.** Cambiar `schema` en un modelo cuya tabla está en
  una migración anterior lo rechaza `makemigrations` con
  `MigrateError::MovedTable`, que nombra ambos lugares. El motor v1 nunca
  mueve una tabla entre bases de datos. Conserva el `schema`, o pasa el
  proyecto al [motor v2](migrations-v2.md) (`manage dbmigrate adopt`), cuya
  operación `move_table` lo hace.
- **La reversión** (`downgrade`, `migrate <target>`) cualifica su DDL
  inverso con los mismos nombres. Borra tablas, nunca una base hermana:
  una hermana vaciada se queda hasta que se purga el tenant.
- **Los planes muestran ambos nombres.** `migrate --dry-run` y
  `downgrade --plan` (también `downgrade --tenant <slug> --plan` bajo
  tenancy) empiezan una migración con tablas ubicadas con
  `-- places: data_warehouse = app_0123456789ab_dw`; `sqlmigrate`, que no
  tiene base de datos, muestra `-- places: logical`.
- **Las migraciones a medio ejecutar no se reanudan.** MySQL confirma cada
  sentencia DDL por separado, así que una migración sobre dos bases puede
  fallar a medias. Como toda migración del motor v1 en MySQL, el fallo es
  `MigrateError::PartiallyApplied`: deja la base como la migración a mano y
  luego `migrate --fake`. El motor v2 sí reanuda.
- **Sin nombres por tenant, no hay ejecución.** Una ejecución de tenant sin
  regla instalada, o bajo `no_tenant = "logical"`, se rechaza antes de
  cualquier DDL: todos los tenants compartirían una base literal. Configura la
  regla, o marca el modelo `managed = false`. Lo mismo vale para `apply_all`
  (el arranque por recorrido de modelos), que rechaza en todo caso un modelo
  gestionado con `schema`.
- **Una regla cambiada se rechaza.** El registry guarda los nombres con los
  que se migró cada tenant, y una ejecución cuyos nombres difieren se detiene
  antes de crear nada. La regla no se cambia nunca una vez que existen tenants
  (ver [bases de tenant](tenant-databases.md#cambiar-la-regla)).
- **Idempotente**: `create-tenant --resume` y `migrate` sobre tenants
  pueden volver a ejecutarse en cualquier momento. Un tenant que falla nunca
  detiene a los demás; el informe nombra el tenant y sus bases:
  `✗ acme [app_0123456789ab_web, app_0123456789ab_dw]: …`.
- Las hermanas compartidas (una entrada del map sin captura) solo contienen
  modelos no gestionados: ninguna migración las crea.

## Actualizar a la 0.51.2

> **La 0.51.0 y la 0.51.1 fueron retiradas (yanked)** — la reconciliación que
> prometían nunca llegó a dispararse de verdad contra bases de datos reales de la
> 0.46–0.50 (la 0.51.0 movió las tablas de media a las migraciones de sistema y
> colisionó; la protección de la 0.51.1 exigía que una migración fuera
> *puramente* `CreateTable`, cosa que ninguna migración generada es).
> **Actualiza directamente a la 0.51.2**, que corrige ambos.

Para un despliegue existente, la actualización es un despliegue corriente — sin
reaprovisionamiento, sin DDL manual:

```bash
cargo run -- migrate
```

El fake-initial protegido gestiona las tablas preexistentes del framework: el
primer `migrate` registra en el registro la migración de sistema cuyas tablas ya
existen sin tocarlas, crea únicamente lo que realmente falta, y deja tus datos en
paz. Si una base de datos está en un estado parcial verdaderamente inconsistente,
el runner se detiene y te dice lo que encontró; resuélvelo con `migrate --fake`
en lugar de forzarlo.

---

## Véase también

- [Guía de `manage`](manage.md#migraciones) — cada verbo de la CLI de migración,
  con ejemplos.
- [Scaffolding](scaffolding.md) — de dónde vienen `migrations/` y
  `system/migrations/`.
- [Modelos](models.md) — el derive a partir del cual se generan las migraciones.
