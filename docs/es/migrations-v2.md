# Motor de migraciones v2: `manage dbmigrate`

El motor v2 es el motor de migraciones que debes usar. Todos los comandos de migración se ejecutan con `manage dbmigrate <verb>`.
Un proyecto creado con `cargo rustango new` empieza en el motor v2 (su `migrations/0001_initial.json` es el primer archivo v2).
Un proyecto más antiguo cambia una sola vez con `adopt`; después, los verbos del motor v1 lo rechazan.

El motor v1 (`manage migrate`, `makemigrations`) queda congelado en 1.0: solo correcciones de errores. Las funciones
nuevas llegan solo al motor v2.

El motor v2 funciona con PostgreSQL, SQLite y MySQL 8.0.16+. No admite MariaDB: todos los verbos, `adopt`
incluido, rechazan un servidor MariaDB antes de escribir nada. Un proyecto MariaDB se queda en el motor v1.

El motor v2 se creó bajo la dirección de [Aleksandr Pastukhanov](https://github.com/apastukhanov). Gracias, Aleksandr.

## Por qué el motor v2

- **Ejecuciones reanudables.** Una ejecución anota cada unidad que termina. Un fallo, un SIGTERM o `--max-duration` la
  detiene limpiamente (salida 75) y la siguiente continúa donde quedó.
- **Expand y contract.** `make` pone los drops, renombrados, movimientos y NOT NULL sobre una columna existente en un
  segundo archivo `phase: contract`, para que el código viejo y el nuevo convivan en un despliegue progresivo.
- **Pasos de datos en Rust.** Un cambio de datos es una función `#[data_step]` con lotes, undo, reanudación y prueba.
  Ver [Pasos de datos en Rust](migrations-v2-data-steps.md).
- **Rollbacks planificados.** `down` planifica todo el rollback antes de ejecutar nada, `--plan` lo imprime, y las
  sondas de reanudación comprueban dónde escribió de verdad cada unidad. Ver [Revertir](migrations-v2-rollback.md).
- **Comprobación de deriva.** `check --drift` compara la base con el estado de sus archivos aplicados.
- **Tres backends.** PostgreSQL, MySQL 8.0.16+ y SQLite, con valores por defecto que deben leerse igual en todos
  (`--backends`, [valores por defecto portables](#valores-por-defecto-portables)).
- **Ejecuciones de flota con tenancy.** Un `apply` migra el registro y luego cada tenant, con canarios, paralelismo y
  presupuesto de fallos. Ver [Con tenancy](#con-tenancy).
- **Alias de esquema.** Un modelo puede vivir en otro esquema u otra base que cada tenant resuelve por nombre.
  Ver [Tablas en otra base de datos](#tablas-en-otra-base-de-datos).
- **Jobs de Kubernetes.** Un código de salida por resultado, modos de arranque y sondas. Ver [Despliegue en Kubernetes](deploying-kubernetes.md).

¿Vienes del motor v1? Ver [Pasar del motor v1 al v2](migrations-v2-switch.md).


- [Todas las operaciones](migrations-v2-operations.md): cada operación que puede contener un archivo, con sus campos y un ejemplo.
- [Pasos de datos en Rust](migrations-v2-data-steps.md): `#[data_step]`, lotes, undo, reanudación y pruebas.
- [Pasar del motor v1](migrations-v2-switch.md): `adopt`, las comprobaciones previas, tenancy y los límites del rollback.
- [Una tabla creada a mano](migrations-v2-adopt.md): `adopt_table` y `adopt_column`, el reemplazo de `--fake`.
- [Revertir](migrations-v2-rollback.md): `down N`, `down --to`, volver a cero, `--cascade`.
- Pruebas de versión: la [matriz de pruebas](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2-test-matrix.md) y la [guía práctica](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2-test-runbook.md) (en inglés).

## Verbos

| Verbo | Qué hace |
|---|---|
| `make [name]` | Escribe el siguiente archivo a partir de tus modelos. Las operaciones de contract (drops, renombrados, traslados, NOT NULL en una columna existente) van a un segundo archivo con `phase: contract`. |
| `apply [<id>]` | Aplica los archivos pendientes y reanuda una ejecución interrumpida. Con un id, aplica solo ese archivo y sus ancestros (padres, `depends_on`). `--plan` imprime el SQL y no ejecuta nada. `<app>:<id>` nombra la app; ver [Apply dirigido](#apply-dirigido). |
| `down [N]` / `down --to <id>` | Revierte los últimos N archivos, o los descendientes de `<id>`. Se planifica por completo antes de ejecutar nada; `--plan` imprime ese plan y no ejecuta nada. |
| `status` | Lista los archivos aplicados, pendientes y parciales. |
| `check` | Revisa archivos, valores por defecto y pasos de datos; en línea también avisa de movimientos largos y de un archivo contract enviado junto con su archivo expand (`MV2-W012`). |
| `check --drift` | Compara la base de datos con el estado de sus archivos aplicados. |
| `sql <id>` | Imprime el SQL que un archivo ejecuta en el backend de esta base de datos (con tenancy, en cada backend en uso); `--dialect pg\|mysql\|sqlite\|all` elige otros. |
| `adopt` | Cambia un proyecto del motor v1: un checkpoint por app y target, y luego desaparecen los archivos v1. |
| `squash <app> <from>..<to>` | Reemplaza la cadena de una app desde su raíz por un checkpoint. |
| `squash --prune <checkpoint>` | Borra los archivos reemplazados cuando todas las bases de datos (todos los tenants, con tenancy) ejecutaron el checkpoint. |

Un `<id>` es `<app>:<id>` (`orders:0002_fields`) o un id solo. Un id solo que tienen varias apps se rechaza, nombrando cada `<app>:<id>`.

## Flags

| Flag | Verbo | Significado |
|---|---|---|
| `--app <app>` | `make`, `squash --prune` | Trabajar en la carpeta de esa app. |
| `--rename t.old:new` / `--no-rename` | `make` | Un drop y un add del mismo tipo: conservar los datos, o borrar y añadir. |
| `--rename old_table:new_table` | `make` | Una tabla se va y llega otra con una columna en común: `rename_table` conserva las filas (la tabla conserva los nombres de sus restricciones). Sin él, o con `--no-rename`, `make` se niega. |
| `--fill t.c=<sql>` | `make` | Valor que una nueva columna NOT NULL escribe en las filas existentes. Un `--fill` para una columna que ya existe se rechaza. |
| `--no-split` | `make` | Dejar las operaciones contract en un solo archivo. |
| `--merge` | `make` | Escribe un archivo de fusión sobre dos leaves. Las ramas que no conmutan se rechazan (`MV2-E033`). |
| `--rebase <id> [--force]` | `make` | Mueve un leaf sobre el otro. Se rechaza si una base de datos ya lo ejecutó o una rama remota lo tiene. |
| `--data-rust <name> [--tables a,b] [--write a,b]` | `make` | Escribe una operación `data_rust`, el esqueleto de su paso y una prueba. `--tables` es la lista de lectura, `--write` la de escritura. Ver [Pasos de datos en Rust](migrations-v2-data-steps.md). |
| `--check` | `make` | Falla si los modelos tienen cambios que ningún archivo contiene. |
| `--backends pg,mysql,sqlite` | `make`, `check` | Los backends en los que corre el proyecto; cada valor por defecto debe ser el mismo texto en todos. Por defecto: el conectado. |
| `--plan` / `--dry-run` | `apply`, `down` | Imprime lo que se ejecutaría; no escribe nada. |
| `--allow-rollback` | `apply` | Permite que `apply <earlier id>` revierta. |
| `--resume-forward` | `apply` | Lleva de nuevo hacia delante un archivo revertido a medias. |
| `--accept-drift <reason>` | `apply` | Registra un checkpoint de adopt sobre una base de datos que difiere de él. |
| `--accept-step-change <step id> --reason <why>` | `apply` | Reanuda un paso `data_rust` parcial o fallido cuyo código cambió. |
| `--accept-archive-size` | `apply` | Permite que un drop con `"restore": "archive"` archive más de 256 MiB. |
| `--accept-failover <reason>` | `apply` | Reanuda tras un failover de MySQL sin terminar la sesión DDL registrada. |
| `--accept-data-loss` | `down` | Permite una reversión que recrea vacías tablas o columnas borradas. |
| `--cascade` | `down --to` | Revierte también los dependientes en otras apps. |
| `--max-duration <secs>` | `apply` | Se detiene entre lotes pasado este tiempo; la siguiente ejecución reanuda. |
| `--offline` | `check` | Omite las comprobaciones que necesitan una base de datos. |
| `--assume-all-applied` | `squash --prune` | Borra sin comprobar las bases de datos. |
| `--database <alias>` | `apply`, `down`, `status` | Trabaja en la cadena `database` de esa base de datos configurada. |
| `--registry`, `--tenant <slug>`, `--all-tenants` | `down` (tenancy) | Qué revertir; uno es obligatorio. Los tenants se revierten antes que el registro. |
| `--abandon-fleet-run` | `apply`, `down` (tenancy) | Reemplaza una ejecución de flota sin terminar en vez de rechazar. |
| `--table-lock-timeout <secs>` | cualquier verbo que migre | Cuánto espera una sentencia un bloqueo; tiene prioridad sobre `[migrate] table_lock_timeout_secs` (5 s). |

Un flag que un verbo no conoce se rechaza; no se ejecuta nada.

SIGTERM o Ctrl-C durante `apply` o `down` (o un arranque con el motor v2) termina la unidad en curso, registra un evento
`stopped` y sale con 75; la siguiente ejecución reanuda (un `down` parado deja su fila en `rolling_back`). `--max-duration`
y `max_batches_per_run` paran igual, también con 75, nunca con 0. Los códigos de salida están en
[manage.md](manage.md#códigos-de-salida): 0 hecho, 65 rechazado, 69 bloqueo perdido o espera agotada, 75 reanudable, 1
cualquier otro error. Un rollback renueva su latido como un `apply`. Una réplica que arranca espera el bloqueo de migración mientras
el latido del titular sea reciente (se renueva cada 30 s) y sale con código distinto de cero solo cuando es más antiguo que
`[migrate] boot_stale_after_secs` (120 s); `[server] migrate_lock_timeout_secs` solo se aplica al motor v1. En SQLite una unidad larga tiene el único bloqueo de escritura, así que el poseedor también
late en un archivo junto a la base de datos (`<archivo de la base>-rgo-beat`, se borra al acabar la ejecución); quien espera lee ese.

La ejecución comprueba la sesión de su bloqueo cada 2 s; una comprobación sin respuesta en 10 s (un camino de red que se quedó mudo) cuenta como bloqueo perdido, la ejecución se detiene y la siguiente reanuda. En PostgreSQL la comprobación pregunta a `pg_locks` si el backend propio del bloqueo aún lo tiene, y el servidor cierra una sesión de bloqueo muda tras cerca de un minuto (keepalive TCP). En MySQL el `wait_timeout` de la sesión del bloqueo es de 60 s, así que el servidor termina la sesión de un cliente mudo y libera el bloqueo cerca de un minuto después. El bloqueo de migración es un bloqueo de sesión, así que el migrador necesita una sesión propia: detrás de PgBouncer en modo transacción (u otro pooler en modo transacción) la ejecución se rechaza con `MigrateError::TransactionPooler` antes de tomar el bloqueo.

Dale al migrador su propia URL con `[migrate] database_url` (o `RUSTANGO__MIGRATE__DATABASE_URL`), que apunte al propio servidor o a un pool en modo sesión; la app mantiene su URL con pool. La migración al arrancar, la comprobación de cabeza del modo wait y los verbos de migración (`migrate`, `downgrade`, `forget-pending`, `dbmigrate`, `migrate-tenants`, `migrate-registry`) se conectan por ella. Bajo tenancy es la URL del registro para las migraciones: el registro y los tenants en modo esquema, que comparten el servidor del registro, migran por ella. Un tenant en modo database migra por su propio `database_url` guardado; apúntalo a su servidor o a un pool en modo sesión, porque detrás de un pooler en modo transacción ese tenant se rechaza y los demás continúan. Las migraciones que inicia un servidor en marcha (aprovisionamiento de tenants, consola de operador) usan los pools de la app.

### Timeouts de sentencias

Una unidad de esquema corre sin timeout de sentencia (PostgreSQL `statement_timeout = 0`, MySQL `max_execution_time = 0`),
para que un valor por defecto del rol o de la base no mate una DDL larga o la creación de un índice. La sentencia de una
unidad de datos corre como mucho 300 s.

### Modos de arranque

`[migrate] boot = "migrate"` (por defecto) aplica al arrancar; `"wait"` nunca migra y mantiene `/ready` en 503 hasta que
la base, cada base configurada a la que apunta un archivo `database` y, con tenancy, el registro y cada tenant tengan
todas las migraciones de este binario (las filas de una versión más nueva no lo frenan); `"off"` no hace ninguna de las
dos. Con `"wait"`, ejecute `manage dbmigrate apply` como Job o initContainer. `[migrate] engine = "v2"` hace que el
arranque rechace un directorio de migraciones que falta o archivos del motor v1; sin él, un directorio que falta se
rechaza igual si la base tiene un ledger del motor v2. Vea [manage.md](manage.md#runserver--run-server) y
[Desplegar en Kubernetes](deploying-kubernetes.md) para Jobs, sondas y códigos de salida en un clúster.

### Apply dirigido

`apply <app>:<id>` (o un id solo que ninguna otra app tenga) aplica únicamente ese archivo y sus ancestros; un error de
escritura se rechaza y no se ejecuta nada. Para un archivo con un alias `database`, la ejecución va a la base propia de
ese alias, con o sin `--database`; las demás cadenas no ejecutan nada. Dos rechazos:

- El destino ya está aplicado y le siguen más archivos: `apply` los revertiría, así que pide `--allow-rollback`
  (o usa `down`).
- `--database <alias>` con un archivo de otra base: rechazado, no se ejecuta nada.

### Tiempo de espera de bloqueo

Cada unidad espera como máximo `[migrate] table_lock_timeout_secs` (5 s) un bloqueo que tiene otra sesión, como una
transacción abierta que leyó la tabla; `--table-lock-timeout <secs>` lo reemplaza en una ejecución. Entonces la
ejecución se detiene con `MigrateError::TableLocked`, que nombra la tabla, y la siguiente continúa. PostgreSQL usa
`lock_timeout`, MySQL `lock_wait_timeout` e `innodb_lock_wait_timeout`. En SQLite los pasos de datos fijan
`busy_timeout` a partir de él; las unidades de esquema esperan el busy timeout del pool. Dos modelos que declaran un
mismo nombre de índice, CHECK o EXCLUDE con definiciones distintas son rechazados por `make` y `check`
(`MigrateError::NameClash`).

### Despliegues progresivos

Durante un despliegue progresivo, un pod más antiguo puede encontrar filas del ledger que escribió una versión más nueva de rustango.

- Una fila cuyo plan escribió una versión más nueva: el arranque, `status` y un `down` simple siguen funcionando.
  Reanudar esa fila, o terminar su rollback, se rechaza.
- Una fila en un estado que añadió una versión más nueva: el arranque deja la fila en paz con un aviso, pero se niega
  (y no ejecuta nada) cuando los archivos de esta versión pasarían por encima de ella. `status` la marca con `[?]`.
  `down` sobre ella, `squash --prune` sobre ella y `check --drift` se rechazan.

Cada rechazo nombra la fila y la versión que la escribió, e indica que actualices rustango.

## Targets

El `target` de un archivo decide dónde se ejecuta. `tenant` se ejecuta en la base de datos única o en cada tenant; `registry` se ejecuta una vez
en el registro de tenancy. `every_database` se ejecuta una vez por base de datos física, antes de la cadena de tenants: la base de datos única o la del
registro y cada base de datos de tenant en modo base de datos (los tenants en modo esquema comparten la del registro). Úsalo para
extensiones que necesita un tenant en modo base de datos. `database` se ejecuta una vez en la base de datos configurada que nombra `"database"`:
regístrala con `rustango::orm::databases::register` antes de migrar; los archivos de una app nombran una sola base de datos.

Con tenancy, `make` escribe los modelos `scope = "registry"` en un archivo `registry` y los demás en un archivo `tenant`.
Una tabla nunca pasa de uno a otro: `make` y `check` rechazan una cadena que tiene una tabla cuyo modelo ahora tiene el
otro scope, y nombran el archivo. Si ninguna base de datos lo aplicó, borra el archivo y vuelve a ejecutar `make`; si no,
escribe una migración que borre la tabla de la cadena equivocada después de mover sus filas.

## Con tenancy

Ejecuta `dbmigrate` desde la CLI de tenancy (`Cli::tenancy()`). Un modelo colocado (un alias de esquema) se migra en la ejecución de cada tenant; ver [Tablas en otra base de datos](#tablas-en-otra-base-de-datos). Allí `apply`, `down`, `status`, `check --drift` y `sql`
trabajan por base de datos: primero el registro, luego cada tenant (también los inactivos). Los verbos del motor v1
(`migrate`, `migrate-tenants`, `migrate-registry`, `downgrade`) rechazan un proyecto v2 y nombran el verbo `dbmigrate`.

- `apply` ejecuta la cadena del registro una vez y luego la de cada tenant, bajo un bloqueo de flota. Flags: `--max-failures N`,
  `--fail-fast`, `--parallel K`, `--canary a,b`, `--active-only`, `--phase expand`, `--allow-mixed-heads`,
  `--abandon-fleet-run`, `--plan`. Los archivos contract se ejecutan solo cuando todos los tenants llegaron a su head expand.
- `down` necesita `--registry`, `--tenant <slug>` o `--all-tenants`. Con tenants y `--registry` a la vez, los tenants
  se revierten primero; el primer fallo lo detiene, así que el registro nunca se revierte más allá de un tenant.
- `down N` cuenta N en el ledger propio de cada base de datos, leído una vez al empezar la ejecución. Si falla a medias, ejecuta
  el mismo comando otra vez: se detiene en los mismos objetivos, así que los tenants ya revertidos no pierden otro archivo.
  Un `down N` distinto se rechaza hasta que esa ejecución termine; `--to <id>` o `--abandon-fleet-run` la reemplaza, y
  `apply` la abandona.
- Revertir un `create_table` borra la tabla con sus filas; `--accept-data-loss` solo protege la recreación vacía de una
  tabla o columna borrada.
- `status` y `check --drift` listan el registro y luego cada tenant.
- Un tenant fallido se lista con su error. Todo rechazo (una ejecución sin terminar de otro plan, un bloqueo en cualquier tenant,
  un `--canary` desconocido) llega antes de cualquier escritura; `[migrate] fleet_canaries` en el arranque avisa de un slug desconocido y lo omite. Los canaries se ejecutan primero, en el orden dado.
- SIGTERM o Ctrl-C durante `apply` o `down`: cada tenant termina su unidad en curso, no empieza ninguna otra base y el
  comando sale con 75. La siguiente ejecución reanuda.
- A los tenants en modo base de datos se llega con conexiones de corta duración, nunca con los pools de tenant de la app: unas tres
  por tenant a la vez, así que el pico sigue a `--parallel`.

El registro guarda una fila por ejecución de flota en `__rustango_fleet_runs__` (dirección, estado, latido; las ejecuciones de `down`
también guardan sus objetivos) y una fila por tenant en `__rustango_tenant_migrations__` (estado, head, clase de error).
Consúltalas para ver el avance de una ejecución; el texto del error solo está en la salida del comando y en el log.

### Arranque con tenancy

El arranque ejecuta la cadena del registro y luego la flota, con `[migrate] fleet_parallel` tenants a la vez (1 por defecto; súbelo
para que un despliegue largo quepa en el timeout de tu deploy). Otra réplica que arranque mientras tanto espera el bloqueo de flota mientras
el latido de la ejecución sea reciente (se renueva cada 30 s); sale con código distinto de cero solo cuando el latido es más antiguo que
`[migrate] boot_stale_after_secs` (120 s). `[server] migrate_lock_timeout_secs` no se aplica aquí. Un SIGTERM
durante la flota de arranque la detiene como arriba, y el servidor sale sin abrir `/ready`.

Una ejecución de flota que se mató (un Job con SIGKILL) deja su registro en `running`. La siguiente ejecución con el mismo
plan la reanuda. Una con otro plan la toma, marcándola `taken_over`, cuando su latido lleva más tiempo que
`[migrate] boot_stale_after_secs` (120 s para la CLI); antes se niega, porque la ejecución puede seguir viva.
`--abandon-fleet-run` la reemplaza de inmediato.

Un tenant que falló en el arranque responde 503 de mantenimiento a cada petición que abre su base de datos (un handler que
nunca toca la base de datos del tenant sigue respondiendo) hasta que una ejecución lo aplique. Un servidor en marcha lee el registro
cada 5 s: un tenant que una ejecución posterior de la CLI deja fallido o revertido (`down --tenant`) también responde 503 allí.

### Permisos

- El login que ejecuta la flota en el registro (Postgres) necesita `CREATE` en la base de datos, `CREATE` en el esquema
  `public` (PG 15+) y `CREATEROLE` mientras los roles de tenant por esquema estén activos; el propietario de la base de datos ejecuta
  una vez `REVOKE TEMPORARY ON DATABASE <db> FROM PUBLIC`.
- Define `RUSTANGO_TENANT_MIGRATOR=user:password` para migrar los tenants en modo base de datos con un login aparte; el login del tenant
  ya no puede escribir el ledger. En Postgres el migrador es dueño de todos los objetos de la base de datos del tenant y el
  login del tenant conserva solo las filas, también en las tablas añadidas después. El login del tenant no debe ser dueño de su base de datos: haz
  al migrador el propietario (`ALTER DATABASE <db> OWNER TO <migrator>`) o ejecuta como superusuario; si no, el tenant se rechaza con esa indicación.
  Para tomar objetos que creó el login, el migrador necesita sus permisos (`GRANT <login> TO <migrator>`).
  En MySQL el migrador necesita `SELECT` en el esquema `mysql` y `GRANT OPTION`.

## Base de datos única: primero expand, luego contract

`apply` en una base de datos única no tiene `--phase`. Despliega primero el archivo expand con `apply <expand id>` y ejecuta `apply`
otra vez (todos los archivos) cuando el código ya no necesite lo que borra el archivo contract. `apply <id>` rechaza un id que ningún archivo
tiene; no se ejecuta nada.

Las bases configuradas corren después de la base por defecto, cada una antes de cualquier base cuyos archivos la
nombran en `depends_on`; bases que dependen una de otra se rechazan al cargar el proyecto. Con `--database`, un
archivo cuyo `depends_on` nombra un archivo aún pendiente en otra base se rechaza antes de ejecutar nada.

## Añadir una columna obligatoria

`make --fill t.c=<valor>` para una nueva columna NOT NULL escribe dos archivos en PostgreSQL y MySQL:

- el archivo expand añade la columna con `<valor>` como valor por defecto: las filas existentes lo reciben y el
  código que aún no conoce la columna sigue insertando;
- el archivo contract quita ese valor por defecto (un `alter_column` solo en su archivo). Después, un insert sin la
  columna falla: publícalo solo cuando ya no corra código antiguo. Para volver atrás, revierte la app antes de este
  paso, no después.

El valor debe ser un literal del tipo de la columna que se lea igual en cada backend configurado: un número,
`true`/`false`, o una cadena, fecha u hora entre comillas simples sin barra invertida. En MySQL se rechazan una
cadena sin `max_length`, un valor JSON y `now()`, porque MySQL copiaría toda la tabla para añadirla. Un valor que
`make` no puede mantener como valor por defecto (una expresión, otra columna) se rechaza con la solución:
`--no-split` escribe en su lugar el `fill` de un paso, que rellena cada fila y no deja valor por defecto; el código
antiguo falla al insertar desde el archivo expand. El mismo rechazo llega cuando los demás cambios de la ejecución no
se pueden dividir en dos archivos.

Solo en SQLite (`--backends sqlite`), `make` escribe el `fill` de un paso: quitar un valor por defecto allí
reconstruye la tabla, y un proyecto SQLite corre en un solo nodo. Con tenancy, un archivo contract espera la cabeza
expand de cada tenant, así que un tenant retrasado o fallido retiene todos los archivos contract.

## Renombrar una columna sin cortes

`rename_column` es un renombrado nativo en el archivo contract: el código antiguo que lee el nombre viejo falla en
cuanto se ejecuta. Para que el código antiguo y el nuevo sobrevivan, usa cinco pasos en tres versiones:

1. Añadir la nueva columna como nullable (`make`) y rellenarla desde la antigua por lotes (una op `data_sql` con
   `batch`, o un [paso de datos en Rust](migrations-v2-data-steps.md)).
2. Publicar código que escribe ambas columnas y aún lee la antigua.
3. Cuando ese código corra en todas partes, rellenar de nuevo (filas del código más antiguo) y publicar código que
   solo lee y escribe la nueva columna.
4. Hacer NOT NULL la nueva columna si hace falta, en un archivo contract.
5. Quitar el campo antiguo del modelo y ejecutar `make`: el borrado va en un archivo contract.

## Escribir un archivo a mano

`make` escribe operaciones de esquema. Escribe las operaciones de datos y de SQL crudo a mano en un archivo nuevo (el siguiente número, con `parents` puesto en el
leaf actual) y ejecuta `check`.

```json
{"engine": 2, "format": 1, "id": "0012_fill_slug", "app": "project", "target": "tenant",
 "parents": ["0011_add_slug"],
 "operations": [
  {"op": "data_sql", "v": 1, "id": "fill_slug_v1",
   "tables": {"read": ["post"], "write": ["post.slug"]},
   "up": {"any": "UPDATE {{t:post}} SET {{c:slug}} = {{c:title}} WHERE {{c:slug}} IS NULL"},
   "down": {"any": "UPDATE {{t:post}} SET {{c:slug}} = NULL"},
   "batch": {"table": "post", "key": "id", "size": 1000}},
  {"op": "raw_sql", "v": 1, "id": "post_title_trgm",
   "up": {"postgres": "CREATE INDEX post_title_trgm ON post USING gin (title gin_trgm_ops)"},
   "down": {"postgres": "DROP INDEX post_title_trgm"},
   "state": [{"op": "add_index", "v": 1, "table": "post", "name": "post_title_trgm",
              "columns": ["title"], "method": "gin", "skipped_on": ["mysql", "sqlite"]}]}
 ]}
```

- `data_sql`: `up` y `down` asocian un backend (`postgres`, `mysql`, `sqlite`) o `any` a una sentencia. Escribe
  `{{t:table}}` y `{{c:column}}` para los nombres (entrecomillados por backend, comprobados contra `tables`) y `{{?}}` para un
  valor de `binds`. `down` es SQL, `{"noop": "<why>"}` o `{"irreversible": "<why>"}`. `on_fresh: "skip"` deja
  el paso fuera de una instalación nueva, también al reanudar una instalación detenida; una reversión deja intactos los datos de ese paso.
- `batch: {table, key, size}` ejecuta el paso en lotes de `size` filas por la `key` única, cada lote en su propia
  transacción; la sentencia debe usar `{{batch_range}}` donde va el rango de claves. Una ejecución interrumpida reanuda a mitad del movimiento.
- `raw_sql`: una sentencia por backend; un backend sin entrada no ejecuta nada. `state` lista las operaciones de esquema que el SQL
  realiza, para que el replay y el drift las conozcan; la reversión ejecuta `down` e invierte `state`. El DDL de MySQL, y todo lo
  que lleve `"tx": "autocommit"`, necesita `"probe": "state"` (o un SQL de sonda) para que una ejecución interrumpida pueda reanudar.
- `skipped_on: [backend]` en un índice (o una extensión) dice que ese backend no lo tiene: el render, la sonda y el drift
  lo omiten allí. `make` lo escribe para un índice parcial, con `INCLUDE` o que no sea btree en los backends que no pueden construirlo.

## Muros de reversión

- Borrar una columna NOT NULL sin valor por defecto no se puede revertir, ni siquiera con `--accept-data-loss`: la columna
  no puede volver vacía. Da al drop `"restore": "archive"`: la ejecución hacia delante copia los valores a una tabla de archivo,
  y la reversión vuelve a añadir la columna y la rellena.
- `drop_table` y otros `drop_column` solo se revierten con `--accept-data-loss` (vacíos), o con una operación de datos
  que declare `restores` y devuelva los valores.
- La reversión sondea las filas antes de ejecutar nada: NULL donde vuelve NOT NULL, duplicados para un índice único
  (también uno parcial), huérfanos para una FK, valores demasiado largos o fuera de rango para un tipo más estrecho, y checks rotos.
  Se imprime cada bloqueo, con la consulta que encuentra las filas.

## Squash

- `squash <app> <from>..<to>` empieza en la raíz de la app (el checkpoint de adopt o el primer archivo); otro `from` se
  rechaza (`MV2-E015`). Para hacer squash más adelante, hazlo otra vez desde el checkpoint: `squash <app> 0023_squash..0030_x`.
  El nuevo checkpoint reemplaza los archivos que reemplazaba el anterior. Un squash desde el checkpoint de adopt
  reemplaza también ese archivo: cambia todas las bases de datos del motor v1 antes de hacer prune.
- El checkpoint lleva el número de `<to>`: `0023_squash.json`.
- Una base de datos que ejecutó todos los archivos reemplazados registra el checkpoint sin SQL; la reversión y `check --drift` lo tratan
  como si estuviera donde se ejecutó el último archivo reemplazado, así que `down` y `down --to <checkpoint>` funcionan como en una instalación nueva.
  Mientras los archivos reemplazados estén en disco, la reversión por debajo del checkpoint los usa; tras `--prune` se detiene ahí.
- Una base de datos que ejecutó solo parte de los archivos reemplazados ejecuta el resto desde los archivos que quedan en disco y luego registra el
  checkpoint. Tras `--prune` se rechaza: migra con la última versión de tu app anterior al squash (los
  ejecuta uno por uno) y despliega después esta.
- `irreversible_below` se pone cuando una operación reemplazada no se pudo revertir (o se reemplazó un checkpoint anterior):
  la reversión se detiene en el checkpoint.
- El checkpoint conserva, en orden, lo que su estado no puede contener: `create_extension`, `raw_sql` con
  `"state": []` (triggers, funciones, vistas) y las operaciones de datos con `on_fresh: "run"`. Una instalación nueva
  crea primero las extensiones, luego las tablas, y ejecuta el resto sobre el esquema final. Un `raw_sql` que declara
  estado queda dentro del estado. Si un archivo posterior del rango cambia lo que nombra un `raw_sql` conservado, la
  instalación nueva fallaría: por eso `squash` rechaza (`MV2-E015`) una operación posterior del rango que renombra,
  borra o mueve una tabla o columna, o añade una expresión (check, default no literal, índice parcial), tras un
  `raw_sql` conservado: haz el squash antes de ese cambio.

## Campos muchos-a-muchos

Una tabla intermedia muchos-a-muchos es una tabla normal en los archivos v2: `make` escribe `create_table` (dos columnas NOT NULL con el tipo
de la clave primaria de cada extremo, ambas la clave primaria, una FK `CASCADE` cada una) y `drop_table`.

## Valores por defecto portables

El `default` de una columna es texto SQL, escrito tal cual en todos los backends. Para un valor que cada backend escribe a su manera,
usa en su lugar `portable_default`: `now`, `true`, `false`, `empty_object` o `empty_array`. `make` lo escribe cuando el valor
por defecto de un modelo corresponde a uno. Un valor por defecto JSON escrito `'{}'::jsonb` o `'[]'::jsonb` corresponde a uno cuando hay varios
backends configurados.

## Tablas del framework

La cadena de sistema del framework es dueña de cada tabla `rustango_*`. Un archivo del proyecto puede declarar una con `extern_table`
y escribir sus filas, pero se rechaza un archivo que cree, altere, borre o renombre una (`MV2-E034`).
`adopt_table` toma una tabla existente: verifica la definición completa y no ejecuta DDL, o crea la tabla en una base de datos nueva. Ver [una tabla creada a mano](migrations-v2-adopt.md).
`adopt_column` toma una columna de la misma manera, y su lista `indexes` toma los índices sobre ella: cada uno se verifica si existe y se crea si falta.
Las apps del sistema se ejecutan antes que tu proyecto, en su propio ledger `__rustango_system_v2`.

### Pasos del sistema

Cada tabla del framework pertenece a una app del sistema con su propia `0001_initial`. Una columna añadida después de su
tabla recibe una app propia, para que un ledger desplegado conserve sus ids. Una es `rustango_tenancy_role_managed`:
añade `rustango_roles.managed`, en false en las filas existentes. Una ejecución tras actualizar a 0.95.0 la aplica sola
antes de tus archivos; tú no la escribes ni la editas. Los roles existentes siguen sin gestionar, y los seeds y los
mapas de roles SSO rechazan un rol sin gestionar. Tras la ejecución, marca cada rol que nombran con
[`manage adopt-role <tenant> <name>`](manage.md#adopt-role-tenant-name) (o marca Managed como superusuario en el admin).
`status` lista los pasos del sistema junto con los demás.


## Cadenas de biblioteca

Una biblioteca puede traer su propia cadena. Guarda los archivos como una carpeta de app normal en su repositorio,
los embebe y llama a `rustango::register_library!(FILES)`. Su comando de sincronización (`manage cms sync` en
rustango-cms) llama a `migrate::library::Library::sync`, que escribe los archivos en `<project>/<app>/migrations/`
con un archivo `library.marker` (JSON, formato 1: crate, versión, app, tablas propias, ids y sumas de los archivos;
no `*.json`, así que ningún lector de migraciones lo toma por un archivo). Haz commit de ambos y sincroniza otra vez
tras cada actualización de la crate. Los archivos corren como archivos del proyecto, en el ledger del proyecto.

- **La carpeta es de la biblioteca.** `make --app <app>`, `squash`, `make --rebase` y `make --merge` sobre ella se
  rechazan (`MV2-E016`), con el nombre de la crate.
- **Los archivos deben coincidir con el marcador.** Un archivo cambiado se rechaza (`MV2-E021`); uno que falta o
  sobra también (`MV2-E001`). `sync` rechaza un archivo editado a mano, un archivo que la biblioteca no trae y una
  versión que cambia un archivo ya entregado. `check` y `apply` avisan cuando el marcador es de otra versión que la
  crate enlazada.
- **Proyectos en el motor v1.** En un proyecto con archivos v1, `sync` escribe solo el marcador y lista las tablas de
  la biblioteca que tiene la cadena v1. `adopt` deja entonces esas tablas fuera del checkpoint del proyecto y lo
  enlaza con `depends_on` al archivo de la biblioteca que tiene cada tabla primero. Sincroniza otra vez para escribir
  los archivos; el primero adopta las tablas (`adopt_table`, sin DDL). Las tablas deben estar en la última versión v1
  de la crate. Un proyecto sin archivos de migración recibe los archivos enseguida.
- **Un proyecto que posee una tabla de la biblioteca** (en un checkpoint o en sus propias ops) se rechaza
  (`MV2-E034`). Deja esas tablas en tu cadena y no uses la carpeta de la biblioteca.
- **Quitar una biblioteca.** Mientras la crate esté enlazada, las filas de su app sin archivos en este build solo
  avisan. Cuando ya no está, sus filas cuentan como las de cualquier app del proyecto: conserva los archivos o la
  crate enlazada.
- **Los archivos registry** de una biblioteca corren solo con tenancy; un `apply` sobre una sola base los rechaza.
- **Los despliegues embebidos** (`migrate_embedded_v2`) embeben `<app>/migrations` como cualquier carpeta de app. No
  comprueban ningún marcador: ejecuta `check` en la CI antes del build.

## Tablas en otra base de datos

Un modelo con `#[rustango(schema = "data_warehouse")]` y una regla
[`[tenancy.schema_aliases]`](models.md#nombres-por-tenant-tenancyschema_aliases) está ubicado: `make` escribe
`"schema": "data_warehouse"` en su `create_table`, el nombre **lógico**, así
que un solo archivo sirve a cada tenant. Cambiar el `schema` de un modelo
escribe un [`move_table`](migrations-v2-operations.md#move_table).

- **Sellos de formato.** Un archivo sigue en `format` 1 y sus operaciones en
  `v` 1 salvo que necesite más: una operación con `schema` es `v` 2, y un
  archivo con un `move_table` o un checkpoint de squash ubicado es `format` 2.
  Una versión anterior los rechaza con "upgrade rustango"; cualquier otro
  archivo no cambia.
- **La ejecución de cada tenant** reclama sus nombres en
  `rustango_tenant_siblings`, crea sus hermanas, concede los permisos y luego
  se ejecuta; la primera ejecución de flota reclama los nombres de todos los
  tenants antes de que corra ninguno. Ver
  [multi-tenancy](tenancy.md#bases-de-datos-hermanas-por-tenant).
- **Planes.** `apply --plan` y `down --plan` imprimen
  `-- places: data_warehouse = app_0123456789ab_dw` por base de datos, y luego
  el SQL con los nombres físicos. Las sondas de reanudación miran donde escribió
  cada unidad, aunque la regla haya cambiado desde entonces.
- **Una regla cambiada se rechaza** antes de escribir nada: los nombres de la
  ejecución deben ser los reclamados. Cambiar la regla para tenants existentes
  no está soportado: el operador no debe hacerlo, y ningún verbo acepta nombres
  nuevos. El informe del tenant muestra `MV2-E036`.
- **`adopt`** conserva el `schema` de una tabla del snapshot del motor v1.
- Rechazos:

| Código | Cuándo |
|---|---|
| `MV2-E035` | Un archivo que ubica (o mueve) una tabla, cargado para una base SQLite, o un archivo `every_database` que lo hace. |
| `MV2-E036` | Un modelo ubicado que la regla no puede servir: un `schema` que su map no tiene, un modelo gestionado en un nombre compartido, una FK hacia un nombre compartido, o un proyecto con tenancy sin regla. |
| `MV2-E037` | Un `create_table` o `move_table` hacia un esquema que ya tiene un nombre necesario (la tabla; en Postgres su clave, secuencia e índices; en MySQL sus checks y FK), o un traslado MySQL de una tabla con triggers. Rechazado antes de cualquier sentencia. |
| `MV2-E038` | Solo MySQL: un `raw_sql` pendiente que crea un trigger o una función, ejecutado por un login sin `SUPER` mientras `@@log_bin` está activo y `log_bin_trust_function_creators` inactivo (el error 1419 del servidor). No se ejecuta nada. Solución: `SET PERSIST log_bin_trust_function_creators = ON` (en RDS o Azure, el grupo de parámetros gestionado), o ejecutar con un login que tenga `SUPER`. |

## Ajustes de `[migrate]`

| Clave | Por defecto | Significado |
|---|---|---|
| `engine` | según los archivos | `"v1"` o `"v2"`: el motor que ejecuta el arranque. Una carpeta de migraciones ausente o archivos del otro motor rechazan el arranque. |
| `boot` | `"migrate"` | `"migrate"`, `"wait"` o `"off"`. Ver [Modos de arranque](#modos-de-arranque). |
| `boot_stale_after_secs` | 120 | Una réplica en espera termina cuando el heartbeat del titular del bloqueo es más viejo. |
| `fleet_parallel`, `fleet_canaries`, `fleet_max_failures`, `fleet_active_only` | uno a uno | La flota en el arranque con tenancy. |
| `table_lock_timeout_secs` | 5 | Cuánto espera una sentencia un bloqueo. Ver [Tiempo de espera de bloqueo](#tiempo-de-espera-de-bloqueo). |
| `database_url` | la URL de la app | La URL con la que se conectan las migraciones, para un pooler en modo transacción. También `RUSTANGO__MIGRATE__DATABASE_URL`. |

## Embeber

`embed_migrations!` mete una carpeta en el binario. Embebe cada carpeta de app y aplícalas juntas; la ejecución
es la de `dbmigrate apply`: primero las apps del sistema, luego cada carpeta, y devuelve un `EmbeddedReport`.

```rust
rustango::migrate::migrate_embedded_v2(&pool, &[
    rustango::embed_migrations!("migrations"),
    rustango::embed_migrations!("blog/migrations"),
]).await?;
```

Migra una sola base de datos. Los archivos del registro se rechazan: un proyecto con tenancy migra con `manage dbmigrate apply`.

### Errores en el código

Una ejecución desde el código devuelve un `MigrateError`, que es `#[non_exhaustive]`: termina un `match` con `_ =>`.
Aquí importan estas variantes.

- `MigrateError::V2 { code, at, msg }`: un archivo o el proyecto es rechazado. `code` es un
  `rustango::migrate::v2::Code` (también `#[non_exhaustive]`); `code.as_str()` y su `Display` dan el id estable
  `MV2-E…`. `at` es el archivo y el puntero JSON, o `project`.
- `MigrateError::Stopped(why)`: una parada planificada (una señal de apagado, `--max-duration`, un límite de lote),
  una unidad fallida o un bloqueo perdido. La siguiente ejecución continúa.
- `MigrateError::TableLocked`: ver [Tiempo de espera de bloqueo](#tiempo-de-espera-de-bloqueo).
- `MigrateError::DataStep(msg)`: el código o una sentencia de un paso de datos falló, o un error reintentable agotó sus
  reintentos. Una ejecución fallida, no un rechazo: salida 1.
- `MigrateError::LockLost` y `MigrateError::HungLockHolder`: se perdió el bloqueo de migración, o su titular dejó de
  latir. Salida 69; reintenta.
- `MigrateError::MigrationsDirMissing`: falta la carpeta de migraciones. Un rechazo: salida 65.
- `MigrateError::TenantsFailed { failed, total, skipped }`: fallaron tenants de una ejecución de flota; cada uno está en
  el informe. Salida 1.

### Códigos de salida

`rustango::migrate::MigrateExit::of(&err)` asigna una clase a un `MigrateError`, y `.code()` da el código de salida del
proceso. `rustango::manage::exit_code(&*e)` hace ambas cosas para una ejecución de `manage`.

| `MigrateExit` | Código | Errores |
|---|---|---|
| `Done` | 0 | Todo aplicado. |
| `Failed` | 1 | Cualquier otro error, incluidos `DataStep` y `TenantsFailed`. |
| `Refused` | 65 | Un rechazo o entrada inválida: `V2`, `Validation`, `MigrationsDirMissing`, `UnsupportedServer` y similares. Repetir no cambia nada. |
| `Lock` | 69 | `LockTimeout`, `LockLost`, `HungLockHolder`, `TableLocked`. Reintentar. |
| `Resumable` | 75 | `Stopped`: SIGTERM, `--max-duration`, un límite de lote. La siguiente ejecución continúa. |

`MigrateExit` es `#[non_exhaustive]`. Ver también [Despliegue en Kubernetes](deploying-kubernetes.md#códigos-de-salida).

## Pasar del motor v1

Ejecuta `manage dbmigrate adopt` una vez. Los pasos completos, las comprobaciones y los límites están en
[Pasar del motor v1 al v2](migrations-v2-switch.md).
