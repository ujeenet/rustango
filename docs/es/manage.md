# Referencia de la CLI `manage`

Esta es la herramienta de línea de comandos de **Rustango**. En un proyecto
generado mediante `cargo rustango new`, un único binario ejecuta cada comando
(«verbo»):

```bash
cargo run                          # runserver (no args = boot the HTTP server)
cargo run -- migrate               # any other verb
cargo run -- --help                # full subcommand list
```

[![One binary runs every manage verb — server, migrations, scaffolders, database utilities, and system commands](../img/manage.png)](../img/manage.png)

> **Fuente:** `rustango::manage` (`Cli`, el despachador de verbos) — detrás de
> la característica `manage` (activada por defecto).
>
> **Versión ejecutable:** cada verbo aquí se ejecuta en un proyecto generado; el
> ejemplo [`getting_started_blog`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/getting_started_blog)
> se maneja con `cargo run -- migrate` y compañía.

> **¿Nuevo con algún término aquí?** *scaffold*, *migration*, *tenant* — consulta
> el [glosario](glossary.md).

El enrutador de comandos vive en [`rustango::manage::Cli`](https://docs.rs/rustango/latest/rustango/manage/struct.Cli.html);
tu `src/main.rs` lo conecta así:

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new().api(urls::api()).run().await
}
```

Los proyectos multi-tenant añaden `.tenancy()` a la cadena. Eso cambia el
enrutador a [`rustango::tenancy::manage`](https://docs.rs/rustango/latest/rustango/tenancy/manage/index.html)
y desbloquea los comandos multi-tenant.

> **Forma más antigua** — los proyectos generados por
> `manage startapp --with-manage-bin` (o los anteriores a v0.16) todavía
> incluyen `src/bin/manage.rs`. Estos usan
> `cargo run --bin manage -- <verb>`. Ambas formas aceptan los mismos verbos.

Dos hooks corren solo con `runserver`, después de las migraciones y antes de
enlazar el puerto; un error detiene el arranque. `.seed(|pool| ..)` inserta filas
de demo (corre en cada arranque, así que hazlo idempotente), y
`.before_serve(|pool| ..)` comprueba que la app puede servir, por ejemplo «la clave
maestra abre la clave de cada tenant». Ambos reciben el pool del registro bajo
`.tenancy()`, si no el de la app; `seed` corre primero.

Cada comando imprime en stdout y termina con un código distinto de cero ante
errores de validación o de E/S. Ejecuta `cargo run -- --help` (o
`<verb> --help`) para obtener la ayuda de uso en línea.

---

## Tabla de contenidos

- [Migraciones](#migraciones)
- [Migraciones de datos](#migraciones-de-datos)
- [Generadores de proyecto / app](#generadores-de-proyecto--app)
- [Generadores de archivos (`make:*`)](#generadores-de-archivos-make)
- [Utilidades de base de datos](#utilidades-de-base-de-datos)
- [Comandos del sistema](#comandos-del-sistema)
- [Comandos de tenancy](#comandos-de-tenancy)
- [Varias réplicas](#varias-réplicas)
- [Subcomandos personalizados](#subcomandos-personalizados)
- [Flujos de trabajo comunes](#flujos-de-trabajo-comunes)
- [Todos los verbos](#todos-los-verbos)

---

## Todos los verbos

Las secciones siguientes explican en detalle los verbos habituales. Esta tabla
es la lista **completa**, tomada de los dos dispatchers (`manage/migrate/mod.rs` y
`tenancy/manage/mod.rs`) en vez de la prosa — así que un verbo que falte en la
guía sigue siendo localizable aquí. Ejecuta `<verb> --help` para sus banderas;
el texto de ayuda manda, esta página no.

Los verbos marcados con **T** requieren la característica `tenancy` y se
alcanzan mediante `Cli::tenancy()`.

### Migraciones y esquema

Un proyecto creado con `cargo rustango new` funciona con el [motor v2](migrations-v2.md): sus verbos de migración son
`dbmigrate <verbo>`. Con tenancy, cada uno cubre el registro y todos los tenants.

| Verbo | Qué hace |
|---|---|
| `dbmigrate make [name] [--app <app>]` | Escribe la siguiente migración a partir de los modelos |
| `dbmigrate apply [<id>] [--plan]` | Aplica las migraciones pendientes; `--plan` las muestra sin ejecutar nada. Con `<app>:<id>`, solo ese archivo y sus ancestros: ver [Apply dirigido](migrations-v2.md#apply-dirigido) |
| `dbmigrate down [<n> \| --to <id>] [--plan]` | Revierte; con tenancy añade `--registry`, `--tenant <slug>` o `--all-tenants` |
| `dbmigrate status` | Migraciones aplicadas y pendientes |
| `dbmigrate check [--offline \| --drift]` | Valida los archivos; `--drift` compara la base de datos |
| `dbmigrate sql <id> [--dialect <db>\|all]` | Muestra el SQL de una migración |
| `dbmigrate adopt` | Pasa un proyecto del motor v1 al motor v2 (en un solo sentido) |
| `dbmigrate squash <app> <from>..<to>` | Escribe un checkpoint; `--prune <id>` borra los archivos reemplazados |

Los verbos siguientes son del **motor v1**: proyectos MariaDB y proyectos aún sin pasar. Rechazan un proyecto del
motor v2 e indican el verbo `dbmigrate` que toca.

| Verbo | Qué hace |
|---|---|
| `makemigrations [name]` / `--empty <name>` | Genera una migración a partir del diff de modelos |
| `migrate [target]` / `--dry-run` / `--squash` / `--fake` | Aplica las migraciones pendientes (`--squash` solo base única, `--fake --all-tenants` solo multi-tenant) |
| `downgrade [N \| <target>] [--plan] [--accept-data-loss]` | Revierte las últimas N migraciones, o las posteriores a `<target>` (ámbito tenant); `--plan` solo imprime el SQL; un drop solo se revierte con `--accept-data-loss` |
| `showmigrations` / `status` | Lista las migraciones y su estado de aplicación |
| `sqlmigrate <name>` | Imprime el SQL que ejecutaría una migración, sin ejecutarlo |
| `forget-pending <name>` | Borra un JSON de migración no aplicada del que no depende ninguna posterior |
| `add-data-op --sql <SQL> [--reverse-sql <SQL>] [--scope <s>]` | Añade una operación de datos escrita a mano |
| `inspectdb [--schema <s>] [--table <t>] [--crate <name>]` | Lee un esquema existente y emite código `#[derive(Model)]`. `--crate <name>` renombra el crate del framework en las líneas `use` emitidas. |

### Datos

| Verbo | Qué hace |
|---|---|
| `dumpdata [--model <name>]... [--exclude <name>]... [--indent <N>] [--output <file>]` | Exporta filas como fixtures JSON. Los flotantes conservan cada bit; una columna JSON con el `null` de JSON se escribe `{"$json": null}`, aparte del NULL de SQL (`null`). `--model` y `--exclude` aceptan `app.Model` o un nombre de modelo simple y se pueden repetir. `--indent 0` escribe una sola línea (por defecto 2). `--output` escribe UTF-8 en un archivo. Con tenancy, `--tenant <slug>` elige los modelos de un tenant; sin él obtienes los del registro. |
| `loaddata <fixture.json> [--fail-fast]` | Vuelve a cargar fixtures JSON. Una carga fallida o parcial no se revierte. Con tenancy, `--tenant <slug>` carga en ese tenant; sin él se cargan los modelos del registro. |
| `flush [--yes] [--app <label>] [--model <name>]` | Vacía todas las tablas de modelos; las banderas limitan el conjunto. Se omiten los modelos no gestionados y las vistas. Postgres usa `TRUNCATE … RESTART IDENTITY` y falla si una tabla fuera del filtro referencia un objetivo (un enlace `ON DELETE CASCADE` desde ella la vacía igualmente en MySQL / SQLite); MySQL / SQLite borran las filas en una transacción, hijos primero, y conservan los contadores de id. Un proyecto con tenancy necesita `--tenant <slug>` y solo vacía ese tenant |
| `prune [--model <name>]... [--except <name>]... [--batch <N>] [--pretend]` | Borra filas viejas; `--batch` borra N filas cada vez, `--pretend` solo cuenta. Mira [`prune`](#prune---batch-n) |
| `db:dump` / `db:restore` / `db:info` | Dump de PostgreSQL (`pg_dump`) / restauración (`psql`) / muestra la base configurada |
| `dbshell` | Ejecuta el cliente nativo (`psql` / `mysql` / `sqlite3`). Solo necesita `DATABASE_URL`, no un pool funcional — se gestiona antes de construir el pool, así que funciona cuando sqlx no puede conectar |

### Scaffolders y generadores

| Verbo | Qué hace |
|---|---|
| `startapp <name>` | Crea un módulo de aplicación |
| `make:viewset` / `make:serializer` / `make:form` | Genera un ViewSet, Serializer o Form |
| `make:job` / `make:scheduled` / `make:worker` / `make:middleware` / `make:notification` / `make:test` | Genera un job de cola, una tarea de intervalo, un binario de worker, middleware, notificación o test |
| `make:api_routes <app> [--tenant]` | Genera el módulo de rutas API de una app |

### Caché, sesiones y correo

| Verbo | Qué hace |
|---|---|
| `createcachetable` / `create-cache-table` `[--table <name>]` | Crea la tabla de caché (y la de sesiones cuando las sesiones van a la BD) |
| `clear-cache [--table <name>]` / `clearsessions` | La vacía; devuelve el número de filas borradas. Sin tabla, avisa de que no hay nada que vaciar |
| `sendtestemail --to <addr> [--from <addr>] [--subject <text>]` | Envía un correo de prueba fijo por el backend configurado. `--from` es por defecto `[mail] from_address`, y `--subject` es `rustango: test email`. |

Los dos verbos de caché necesitan la característica `cache`; sin ella no aparecen en `--help` y lo dicen al ejecutarlos.

### Trabajos y workers

| Verbo | Qué hace |
|---|---|
| `run-workers` | Ejecuta lo que registró `Cli::jobs`, `Cli::scheduler` o `Cli::tenant_jobs`, sin servidor HTTP. Ver [`run-workers`](#run-workers) |
| `reseal-jobs [--apply]` | Vuelve a sellar los payloads de trabajos sellados con la `RUSTANGO_SECRET_KEY` actual (`jobs-postgres`); un ensayo sin `--apply`. Con tenancy cubre el registro y cada tenant |

### Introspección

| Verbo | Qué hace |
|---|---|
| `showmodels [--format plain\|json] [--app <label>]` | Cada modelo registrado, ordenado para una salida determinista |
| `showurls [--format plain\|json]` | Cada ruta con nombre, ordenada |
| `check [--deploy]` | Comprobaciones de salud, cambios de modelos sin migración y migraciones sin aplicar; `--deploy` añade las auditorías de producción |
| `create-admin` | Crea una fila `AdminUser` para proyectos que usan `admin::Builder::with_session_auth`. **No** está condicionado a `tenancy` — recibe un `&Pool` simple y escribe `rustango_admin_users`, creando la tabla si falta. La única forma de conseguir un primer login de admin en un proyecto sin tenancy. La contraseña se da con `--password <p>`, `--password-stdin` (la deja fuera del historial del shell) o `--generate`, o se pide en un prompt. `--skip-validation` salta las reglas de fortaleza; `--superuser` crea un superusuario. |
| `reset-password <username>` / `change-password <username>` | Fija la contraseña de un usuario admin (una sola base); `change-password` comprueba antes la actual. Mismas opciones de contraseña que `create-admin` |
| `set-admin-active <username> --on\|--off` | Desactiva un usuario admin (sus sesiones terminan) o lo reactiva |
| `reset-admin-totp <username>` | Quita el dispositivo de dos factores de un usuario admin tras perder el teléfono. Auditado con origen `cli` |
| `create-admin-role <name> [--perm <codename>]...` | (`admin-staff`) Crea un rol de staff con estos permisos. Rechaza codenames desconocidos. Repetirlo no cambia nada |
| `grant-admin-role <username> <role>` / `revoke-admin-role <username> <role>` | (`admin-staff`) Añade un usuario admin a un rol o lo quita. `create-admin --role <name>` lo hace al crearlo |
| `list-admin-roles [--user <username>]` | (`admin-staff`) Muestra cada rol y sus permisos, o los roles de un usuario |
| `about` / `version` / `--version` | Información de build y versión |
| `docs` | Abre la documentación |

### Usuarios y acceso **T**

| Verbo | Qué hace |
|---|---|
| `create-superuser <slug> <username>` / `set-superuser <slug> <username> [--on\|--off]` | Crea un superusuario, o promociona a un usuario existente. `--off` degrada al usuario; `--on` es el valor por defecto. |
| `create-user` / `create-operator` | Crea un usuario de tenant o un operador |
| `reset-password` / `change-password` | Recuperación de contraseña de usuario de tenant. `change-password` toma la contraseña actual de `--current-stdin` o de `RUSTANGO_CURRENT_PASSWORD` fuera de una terminal; `--current` en argv emite un aviso |
| `set-password-link <slug> <username>` | Imprime un enlace de un solo uso para que el usuario fije su propia contraseña |
| `reset-operator-password` / `change-operator-password` | Recuperación de contraseña de operador; `change-operator-password` lee la contraseña actual igual que `change-password` |
| `set-operator-active` | Activa o desactiva un operador |
| `reset-operator-totp <username>` | Quita el dispositivo de dos factores de un operador tras perder el teléfono. Auditado en el registry con origen `cli` |
| `create-role` / `adopt-role` / `assign-role` / `revoke-role` / `list-roles` | Roles |
| `grant-perm` / `revoke-perm` | Permisos por codename |
| `clear-builtin-grants [<slug>]` | Con `GrantSource::replace`, vacía las tablas de concesión del framework de un tenant (sin slug en una base única) |
| `seed-permissions [--slug <s>]` | Añade a cada tenant las filas de permisos y de tipos de contenido que falten; se puede repetir |
| `create-api-key` | Emite una clave de API |
| `revoke-passkey <slug> <username> [--credential <id>]` | Borra una passkey de un usuario de tenant, o todas (característica `passkey`) |

### Tenants **T**

| Verbo | Qué hace |
|---|---|
| `create-tenant` / `edit-tenant` / `list-tenants` | Aprovisionar, editar, listar |
| `check-tenants` / `repair-tenant <slug> [--storage-mode <m>] [--backend <b>]` | Listar las filas del registro cuyo modo de almacenamiento o backend no se puede leer / reescribir uno de esos valores (no mueve datos) |
| `drop-tenant` / `purge-tenant` | Desactivar (reversible) / destruir (no) |
| `migrate-tenants` / `migrate-registry` | Motor v1: aplica migraciones a todos los tenants, o al registro. En el motor v2, `dbmigrate apply` hace ambas cosas |
| `migrate-tenant-storage <slug> --to schema\|database [--database-url <s>] [--schema-name <s>] [--allow-extension <name>]... [--drain-secs <n>] [--dry-run]` | Mueve un tenant entre modos de almacenamiento. Solo Postgres. Véase [`migrate-tenant-storage`](#migrate-tenant-storage). |
| `add-host` / `remove-host` / `list-hosts` / `set-host-enabled` | Enrutado por host |
| `add-db-server` / `edit-db-server` / `list-db-servers` / `test-db-server` / `remove-db-server` | Servidores de bases de datos guardados |
| `test-tenant-connection` | Verifica que la base de un tenant es alcanzable |
| `reseal-tenant-secrets [--apply]` | Vuelve a sellar las URL de tenant, las contraseñas de servidor y los secretos TOTP de operador y SSO y las columnas `Cast<EncryptedString>` guardados con la `RUSTANGO_SECRET_KEY` actual; sin `--apply` es una prueba en seco |
| `prewarm-pools` | Abre los pools de tenants antes de la primera petición |
| `ensure-tenant-roles [--tenant <slug>] [--check \| --adopt \| --rotate \| --rotate-generation \| --discard-old]` | El login propio de cada tenant: crearlo, comprobarlo, adoptarlo o rotarlo |
| `run-server` / `runserver` | Ejecuta el servidor multi-tenant |
| `run-workers` | Ejecuta las colas de trabajos y el planificador sin servidor HTTP |
| `init` / `init-tenancy` / `wizard` / `menu` / `actions` | Puntos de entrada de configuración e interactivos |

**Primer administrador.** `create-tenant <slug> … --admin-email <e> [--admin-username <u>]`
crea un superusuario tras las migraciones, antes de que el tenant entre en
servicio; si falla, la ejecución se revierte. El administrador no recibe
contraseña. El verbo imprime una vez un enlace para fijar la contraseña: funciona
una sola vez, caduca en 72 horas y solo en este tenant. Dáselo al administrador.
Está firmado con la clave de sesión de tenant del servidor
(`RUSTANGO_SESSION_SECRET`, o el archivo de clave de desarrollo), así que ejecuta
la CLI con la misma clave que el servidor. Fuera del nivel prod, si falta
`./var/.rustango_tenant_session.key`, se crea como lo crea el servidor, así que
funciona antes del primer arranque del servidor. `set-password-link <slug> <username>`
imprime uno nuevo.

### Audit **T**

| Verbo | Qué hace |
|---|---|
| `audit-log` | Lee el registro de auditoría |
| `audit-cleanup` | Lo recorta |
| `sso-deactivate-idle` | Desactivar usuarios SSO inactivos en cada tenant |

### MCP **T**

Documentado por completo en [la guía MCP](mcp.md).

| Verbo | Qué hace |
|---|---|
| `create-agent` / `list-agents` / `rotate-agent-secret` | Agentes |
| `create-skill` / `list-skills` / `grant-skill` / `revoke-skill` | Skills |
| `map-skill-permission` / `unmap-skill-permission` | Vincula un skill a un permiso |
| `create-user-key` / `list-user-keys` / `revoke-user-key` | Credenciales MCP por usuario |
| `list-runs` / `show-run` | Historial de ejecuciones |

---

## Migraciones

> **Motor v1.** Esta sección cubre los verbos del motor v1 (proyectos MariaDB y proyectos aún sin pasar).
> Un proyecto creado con `cargo rustango new` funciona con el motor v2: consulta [`manage dbmigrate`](migrations-v2.md).

### `makemigrations [name]`

Genera un archivo de migración a partir de los cambios en tus modelos.
Compara tus modelos registrados con la última
instantánea de esquema guardada en `migrations/` y escribe un nuevo archivo JSON
con lo que haya cambiado.

```bash
cargo run -- makemigrations                          # auto-name (e.g. 0004_add_slug_to_posts)
cargo run -- makemigrations rename_status_to_state   # custom suffix
```

**Cambios detectados automáticamente:**
- `CreateTable` / `DropTable`
- `AddColumn` / `DropColumn`
- `AlterColumnType` / `AlterColumnNullable` / `AlterColumnDefault` / `AlterColumnMaxLength`
- `AlterColumnUnique`
- `CreateIndex` / `DropIndex`
- `AddCheckConstraint` / `DropCheckConstraint`
- `CreateM2MTable` / `DropM2MTable`

**NO detectados automáticamente** (renombrar vs. eliminar+añadir es ambiguo):
- `RenameTable`, `RenameColumn` — usa `--empty` y edita el JSON. Una
  excepción: un `src_col` / `dst_col` M2M cambiado con el mismo `through` se escribe
  como `RenameColumn`, para que la tabla intermedia conserve sus filas.

Una columna eliminada junto a una columna nueva del mismo tipo en una tabla
parece un campo renombrado, y eliminar+añadir borraría sus datos.
`makemigrations` lo rechaza y nombra las columnas; escribe el `RenameColumn`
como abajo, o pasa `--drop-and-add` para eliminar y añadir a propósito. Una
tabla eliminada junto a una tabla nueva con las mismas columnas (un `table =`
cambiado) se rechaza igual; escribe un `RenameTable` en su lugar. Cada otro
`DropColumn` o `DropTable` avisa de que sus datos se pierden.

### `makemigrations --app <app>`

Limita la migración a una sola app. Escribe en el propio directorio
`<project_root>/<app>/migrations/` de esa app y solo mira los modelos que
pertenecen a ella.

```bash
cargo run -- makemigrations --app blog
cargo run -- makemigrations --app blog backfill_slugs
```

### `makemigrations --scope <registry|tenant>`

Solo multi-tenant. Escribe una única migración solo para los modelos de un
scope — aquellos cuyo atributo `#[rustango(scope = "...")]` coincide. (Las
tablas «registry» se comparten entre todos los tenants; las tablas «tenant»
viven por tenant.) Sin este flag, un `makemigrations` simple en un proyecto de
tenancy divide automáticamente los cambios en DOS archivos — uno para los
modelos de registry, otro para los modelos de tenant — de modo que las tablas
compartidas del framework (`Org`, `Operator`) no se filtren en las migraciones
por tenant que ejecuta `migrate-tenants`.

```bash
cargo run -- makemigrations                       # tenancy: writes 0NN_<auto>.json (registry) + 0MM_<auto>.json (tenant) as needed
cargo run -- makemigrations --scope tenant        # explicit single-scope diff
cargo run -- makemigrations --scope registry      # explicit single-scope diff
```

Por qué importa la división: antes de v0.24.2, un `makemigrations` simple en un
proyecto de tenancy agrupaba operaciones sobre `rustango_operators` (una tabla
de registry) dentro de una migración de tenant. Cuando `migrate-tenants`
ejecutaba ese archivo, `rustango_operators` se resolvía vía `search_path` a la
copia de registry y chocaba con la restricción que ya estaba allí.

### `makemigrations --empty <name>`

Crea una migración en blanco (sin operaciones `forward`) para que la rellenes a
mano. Úsala cuando necesites
escribir operaciones de datos u operaciones de renombrado que el autodetector no
puede generar. Edita el JSON resultante tú mismo.

```bash
cargo run -- makemigrations --empty rename_status_to_state
# Then edit migrations/0005_rename_status_to_state.json:
#   "forward": [
#     {"schema": {"RenameColumn": {"table": "posts", "old_column": "status", "new_column": "state"}}}
#   ]
```

### `makemigrations --merge`

Corrige un historial de migraciones que se ha dividido en dos ramas.
Esto ocurre cuando
dos personas ejecutan cada una `makemigrations` en su propia rama de
característica, de modo que ambos archivos nuevos apuntan al mismo padre. Tras
fusionar ambas ramas, el historial tiene dos «hojas» (puntos finales), y
`makemigrations` se niega a ejecutarse hasta que se fusionen.

`--merge` detecta esto y escribe un `NNNN_merge.json` vacío cuyo padre apunta a
la última hoja en orden alfabético y cuyo `merges` nombra las demás,
reunificando el historial en una sola cadena. Su instantánea de esquema une las
instantáneas de las ramas, así que los cambios de modelo aún sin migrar aparecen
en el siguiente `makemigrations`.

```bash
cargo run -- makemigrations --merge
# wrote migrations/0004_merge.json
#     merge node — empty `forward`, anchors the chain after divergent leaves
```

- **Ya es una sola cadena** → imprime `no merge needed` y termina limpiamente.
  Seguro de ejecutar en un historial sano.
- **Historiales realmente separados** (no una colisión de ramas) → da un error
  en lugar de inventar un padre.
- **No se puede combinar** con `--empty`, `--app`, `--scope` ni un nombre
  posicional.

### `migrate`

Aplica todas las migraciones pendientes a la base de datos, en orden. Este es el comando
que ejecutas después de `makemigrations` para cambiar realmente tu esquema.

```bash
cargo run -- migrate
cargo run -- migrate --dry-run                       # print SQL without writing
```

Cada archivo se ejecuta dentro de una transacción por defecto, de modo que un
fallo revierte todo el archivo. Establece `"atomic": false` en el JSON para no
usarla — la necesitas para sentencias como `CREATE INDEX CONCURRENTLY` que no
pueden ejecutarse dentro de una transacción.

Una sentencia espera como máximo `[migrate] table_lock_timeout_secs` (5 s) un bloqueo que tiene otra sesión; después la
migración falla con `MigrateError::TableLocked`. `--table-lock-timeout <secs>` lo reemplaza en una ejecución de
cualquier verbo que migre, `runserver` incluido. Ver
[Tiempo de espera de bloqueo](migrations.md#tiempo-de-espera-de-bloqueo).

En **modo tenancy** (`Cli::tenancy()`), `migrate` es consciente del scope:
primero aplica las migraciones de registry a la base de datos de registry
compartida, luego aplica las migraciones de tenant a través de cada tenant
activo. Para un control más fino, usa [`migrate-registry`](#migrate-registry) /
[`migrate-tenants`](#migrate-tenants). Los tres aplican también las carpetas `<app>/migrations/` junto a
`migrations/`, como hace el servidor al arrancar.

### `migrate <target>`

Migra a un punto concreto del historial, hacia adelante o hacia atrás.
Nombra una migración para moverte a ella; el
objetivo especial `zero` deshace todo.

```bash
cargo run -- migrate 0003_add_slug      # forward to 0003
cargo run -- migrate 0001_initial       # roll back to 0001 (unapply 0002+)
cargo run -- migrate zero               # unapply EVERY migration
```

Un objetivo que un squash aplicado reemplazó se rechaza: moverse a él
desharía el squash y sus filas. Apunta al squash o a una migración fuera de
él. Revertir rechaza una migración que el ledger no ha aplicado.

### `migrate --squash`

> **Solo base única.** El `migrate` multi-tenant (`Cli::tenancy()`) rechaza
> `--squash`.

Colapsa cada migración **pendiente** (sin aplicar) en un único diff recién
generado — la escotilla de escape para la iteración de desarrollo, para cuando
una pila de migraciones a medio terminar es más fácil de regenerar que de
arreglar. Se niega a tocar cualquier cosa ya aplicada.

```bash
cargo run -- migrate --squash
```

El archivo regenerado registra los nombres que colapsó en su lista `replaces`.
Eso importa en el momento en que hay otra base de datos involucrada: el checkout
de tu colega, staging o CI puede que ya hayan aplicado algunos de los archivos
que acabas de borrar. Sin `replaces`, el `CREATE TABLE` del archivo nuevo
chocaría allí; con él, el runner **reconcilia** en su lugar (ver más abajo).

### Reconciliación de squash

Un squash recrea el estado final de las migraciones que reemplaza, así que lo
que el runner debería hacer depende por completo de lo que la base de datos de
destino ya contenga. Lo decide automáticamente:

| estado de la base de datos | qué ocurre |
|---|---|
| nueva — sin historial, sin tablas | el squash se ejecuta de verdad |
| cada migración reemplazada está en el ledger | registrado, predecesores marcados como obsoletos, **sin DDL** |
| las tablas existen pero el ledger no tiene historial | registrado, **sin DDL** — el ledger se alinea a posteriori con las tablas existentes |
| solo están presentes *algunas* filas / tablas reemplazadas | **rechazado**, nombrando lo que falta |

El caso parcial es deliberadamente un error rotundo: ninguna elección automática
es segura ahí, así que el runner se detiene y te dice lo que encontró en lugar
de adivinar. Resuélvelo con `migrate --fake` (abajo).

Las migraciones sustituidas por un squash aplicado se tratan como aplicadas, así
que puedes dejar los archivos viejos en disco durante una o dos releases — los
despliegues que nunca las ejecutaron migran hacia adelante correctamente de
todas formas.

Las migraciones ordinarias (que no son squash) no se ven afectadas: una
migración simple cuya tabla ya existe sigue fallando ruidosamente, porque eso es
un conflicto real y no un historial conocido-equivalente.

### `migrate --fake <name>`

`--all-tenants` necesita un proyecto multi-tenant (`Cli::tenancy()`); `--fake` y
`--system` funcionan también con una base única.

Marca una migración como aplicada **sin ejecutar su SQL** — la escotilla de
escape del operador para cuando la base de datos ya está en el estado de destino
pero el ledger no lo sabe (una BD configurada fuera de banda, una tabla de
ledger eliminada, una migración parcialmente exitosa, un squash parcial
rechazado). Repite el flag para reparar varias filas de una vez.

```bash
cargo run -- migrate --fake 0004_add_indexes
cargo run -- migrate --fake 0004_add_indexes --system        # framework's own chain
cargo run -- migrate --fake 0004_add_indexes --all-tenants   # every active tenant
```

El nombre se valida primero contra el directorio de migraciones, de modo que un
error de tipeo no puede colar una fila falsa. Marcar es idempotente.

`--system` apunta a la propia cadena de migraciones del framework
(`system/migrations/`, registrada en `__rustango_system_migrations__`) en lugar
de la de tu proyecto. `--all-tenants` extiende la marca a través de cada tenant
activo, informando de cada uno y continuando más allá de los fallos — las tablas
del framework viven por tenant, así que repararlas es un trabajo por tenant.

### `downgrade [N | <target>]`

`<target>` solo funciona en un proyecto multi-tenant; el `downgrade` de base
única recibe un número de pasos.

Revierte las últimas N migraciones aplicadas (por defecto 1). Cada migración debe ser reversible: los cambios
de esquema se revierten automáticamente, pero las operaciones de datos necesitan
un `reverse_sql` definido o el rollback falla.

```bash
cargo run -- downgrade                  # one step
cargo run -- downgrade 3                # three steps
```

En un proyecto multi-tenant, `downgrade` revierte las migraciones del registro.
Las migraciones de tenant están en el registro de cada tenant:

```bash
cargo run -- downgrade --tenant acme    # un tenant
cargo run -- downgrade 2 --all-tenants  # cada tenant activo, dos pasos cada uno
```

Los tenants pueden estar en versiones distintas. `--all-tenants`
muestra el plan de cada tenant sin cambiar nada; añada `--yes` para
ejecutarlo. Nombre una migración en lugar de N para revertir todo lo
aplicado después de ella:

```bash
cargo run -- downgrade 0001_initial --all-tenants        # el plan
cargo run -- downgrade 0001_initial --all-tenants --yes  # ejecutarlo
```

`--plan` imprime el SQL del rollback, con el nombre físico de cada schema
lógico, y no ejecuta nada:

```bash
cargo run -- downgrade 2 --plan                 # base de datos única
cargo run -- downgrade 2 --tenant acme --plan   # un tenant
```

### `showmigrations` / `status`

Lista cada migración y si se ha aplicado.
`[X]` significa aplicada, `[ ]` significa aún pendiente.

```bash
cargo run -- showmigrations
cargo run -- status                     # alias
```

Salida:

```
Migrations in ./migrations:
  [X] 0001_initial
  [X] 0002_add_status
  [ ] 0003_add_slug
System migrations in ./system/migrations:
  [X] 0001_create_rustango_audit_log_and_rustango_content_types
```

Una fila reemplazada por un squash aplicado muestra `[X] <name> (replaced by a squash)`.

---

## Migraciones de datos

> **Motor v1.** `add-data-op` escribe archivos del motor v1. En el motor v2, un cambio de datos es una op `data_sql` o un
> [paso de datos en Rust](migrations-v2-data-steps.md).

### `add-data-op`

Añade un paso de datos en SQL crudo a una migración sin editar el JSON a mano.
Recurre a esto cuando necesites transformar filas existentes — rellenar una
columna, limpiar datos — como parte de una migración. El resultado es una
migración de datos que ejecuta SQL crudo, generada para ti desde la línea de
comandos.

```bash
# New migration with up + down
cargo run -- add-data-op \
    --sql "UPDATE posts SET slug = lower(title)" \
    --reverse-sql "UPDATE posts SET slug = NULL" \
    --name backfill_post_slugs

# Append to an existing migration
cargo run -- add-data-op \
    --to 0003_add_slug \
    --sql "UPDATE posts SET slug = id::text"

# Irreversible (no rollback)
cargo run -- add-data-op \
    --sql "DELETE FROM legacy_data" \
    --name purge_legacy
```

| Flag | Requerido | Descripción |
|---|:-:|---|
| `--sql <SQL>` | sí | SQL hacia adelante que se ejecuta en `migrate` |
| `--reverse-sql <SQL>` | no | SQL de rollback en `unapply`; omítelo para hacerla irreversible |
| `--name <name>` | no | Sufijo del nombre de la nueva migración; por defecto `data_op` |
| `--to <migration>` | no | Añadir a una migración existente en lugar de crear una |

Omite `--reverse-sql` y el paso se marca como `reversible: false` — cualquier
intento de revertirlo falla de inmediato.

---

## Generadores de proyecto / app

### `cargo rustango new <name>` *(binario aparte)*

Crea un proyecto **Rustango** completamente nuevo. Esta es una herramienta aparte, así que instálala
primero con `cargo install cargo-rustango`. Elige entre tres plantillas:

```bash
cargo rustango new myblog                          # default = fullstack (ORM + admin)
cargo rustango new myapi --template api            # JSON-only, no admin
cargo rustango new shop --template tenant          # multi-tenancy
```

Escribe:

```
<name>/
  Cargo.toml
  .env.example
  .gitignore
  rust-toolchain.toml
  docker-compose.yml
  Dockerfile                                (deploy image — multi-stage, release, non-root)
  Dockerfile.dev                            (cargo-watch image docker-compose.yml builds)
  .dockerignore
  README.md
  config/default.toml                       (shared knobs)
  config/{dev,staging,prod}_settings.toml   (per-tier overrides)
  migrations/                               (your app's migrations)
  system/migrations/                        (engine v1 only: framework tables, generated — commit them)
  src/{lib,main,models,views,urls}.rs
```

El nivel `config/` es la fuente de los ajustes: `default.toml` guarda lo que
comparten todos los entornos y un `<env>_settings.toml` lo sobrescribe,
seleccionado en tiempo de ejecución por **`RUSTANGO_ENV`** (`dev` por defecto),
así que un `cargo run` recién sacado funciona sin editar ningún TOML. Entre
ellos llevan el ajuste del pool `[database]`, `[admin]`, `[mcp]` y la política
`secure_cookies` — y son lo que lee la auditoría de ajustes de
[`check --deploy`](#check---deploy). El contenido por nivel está en
[Scaffolding](scaffolding.md).

Todas las plantillas incluyen una carpeta `system/migrations/` **vacía**. En
el motor v2 se queda vacía: las tablas propias del framework vienen en
rustango, y la imagen no copia la carpeta. En el motor v1 (MariaDB) las tablas
del framework (`rustango_orgs`, `rustango_users`, roles/permisos, …) se generan
en ella a partir de los modelos compilados en el primer `cargo run -- migrate`;
haz commit de ellas. Consulta [`migrate`](#migrate) /
[`migrate-registry`](#migrate-registry).

### `startapp <name> [flags]`

Crea una nueva app (un módulo de característica) bajo `src/<name>/`.
Úsalo para mantener agrupados los modelos, vistas
y URLs de una parte de tu proyecto.

```bash
cargo run -- startapp blog
cargo run -- startapp shop --with-manage-bin             # also writes src/bin/manage.rs
cargo run -- startapp shop --into apps                   # write under src/apps/shop/ instead
```

Crea:

```
src/<name>/
  mod.rs
  models.rs      (a starter model named after the app)
  views.rs
  urls.rs
  tests.rs
```

Seguro de volver a ejecutar — los archivos existentes se dejan intactos. También
registra el módulo: `pub mod <name>;` en `src/lib.rs` (o `mod <name>;` en
`src/main.rs` cuando no hay `lib.rs`), más una línea
`.merge(crate::<name>::urls::api())` en el agregador `api()` de
`src/urls.rs`. Cuando no puede modificar un archivo, imprime la línea que hay
que añadir.

---

## Generadores de archivos (`make:*`)

Estos crean archivos de inicio para bloques de construcción comunes. Cada generador escribe en `src/<snake_name>.rs` (o `tests/<snake_name>.rs`
para `make:test`) y:

- Comprueba que el nombre es válido (PascalCase, letras/dígitos/guion bajo) —
  estos generadores emiten un **tipo**, así que el nombre es un nombre de tipo.
  `make:test` es la excepción: emite un archivo de funciones de test, así que
  acepta cualquier identificador de Rust y `make:test post_smoke` funciona como
  se muestra abajo.
- Lo convierte a snake_case para el nombre del archivo (`PostViewSet` →
  `post_view_set.rs`).
- No sobrescribe un archivo existente.
- Te recuerda que añadas `pub mod X;` a tu `lib.rs`.

### `make:viewset <Name> [--model <Model>] [--tenant | --no-tenant] [--crate <path>]`

Genera un recurso REST CRUD completo para un modelo.

**Dos plantillas, elegidas por ti.** El `#[derive(ViewSet)]` de pool único
captura un solo pool al montar, lo cual es incorrecto para un proyecto con
tenancy — así que el generador elige entre dos formas. Orden de resolución:
`--no-tenant` gana, luego `--tenant`, luego la **detección automática** —
`tenancy` en la lista de features de la dependencia `rustango` en `Cargo.toml` —
y si no, la plantilla de pool. Cuando la detección automática elige el modo
tenant, lo indica por stdout y nombra `--no-tenant` como override.

```bash
cargo run -- make:viewset PostViewSet --model Post
cargo run -- make:viewset PostViewSet --model Post --no-tenant   # forzar la forma de pool
```

Plantilla de pool — `src/post_view_set.rs` generado:

```rust
#[derive(ViewSet)]
#[viewset(model = Post, fields = "id, ", filter_fields = "", search_fields = "", page_size = 20, read_only)]
pub struct PostViewSet;
```

Empieza como `read_only`. Para servir escrituras, protégelas antes: con
`tenancy`, añade `permissions(create = "...", ...)` detrás de una capa de auth y
quita `read_only`; en una app de una sola base, pon tu propia capa de auth delante
y cambia `read_only` por `allow_anonymous` (ahí los codenames impiden montar); [Primeros pasos, Paso 14](getting-started.md#paso-14-registro-inicio-de-sesión-y-autenticación-jwt)
muestra esa capa. `--model Post`
busca `Post` en `src/models.rs` o en el `models.rs` de una app y lo importa desde
ahí; `--model blog::models::Post` da la ruta directamente.

Móntalo en `src/main.rs` con el pool del servidor:
`.nest_with("/api", |pool| myapp::post_view_set::PostViewSet::router("/posts", pool))`. La ruta es la tabla del modelo (aquí `posts`); el nombre snake del modelo si aún no está compilado.

Plantilla de tenant — **no es un derive**. Emite un
`pub fn router() -> Router<()>` construido a partir de
`ViewSet::for_model(Post::SCHEMA, &["id"])`, con
`.permissions_for_model::<Post>()` activo y el resto de la cadena del builder
(`filter_fields` / `search_fields` / `ordering` / `ordering_fields` /
`page_size` / `read_only`) esbozado en líneas comentadas, y termina en
`.tenant_router("/api/posts")`. La conexión se resuelve por petición mediante el extractor `Tenant`
en lugar de capturarse una sola vez al montar, así que un único `router()` sirve
a todos los tenants.

Móntalo con: `.merge(crate::post_view_set::router())` — **no** con la línea
`PostViewSet::router(path, pool)` de arriba.

`--crate <path>` renombra el crate del framework en las líneas `use` generadas,
para proyectos que importan `rustango` con otro nombre.

### `make:serializer <Name> [--model <Model>]`

Genera una estructura `#[derive(Serializer)]` — controla cómo un modelo se
convierte hacia y desde JSON.

```bash
cargo run -- make:serializer PostSerializer --model Post
```

### `make:form <Name>`

Genera una estructura `#[derive(Form)]` para validar y procesar la entrada de un
formulario.

```bash
cargo run -- make:form ContactForm
```

### `make:job <Name>`

Genera un `jobs::Job` — una struct de payload más la implementación del trait,
con `NAME`, `MAX_ATTEMPTS` y `async fn run(&self)`. Es trabajo que encolas desde
un handler y que un worker ejecuta después.

`run` recibe **solo la payload**: ni pool, ni tenant, ni contexto de request.
Lleva en sus campos todo lo que el job necesite.

```bash
cargo run -- make:job SendReceipt
```

Para trabajo que se ejecuta con un temporizador en lugar de desde una cola,
consulta `make:scheduled`.

### `make:scheduled <Name>`

Genera una tarea de intervalo fijo para `scheduler::Scheduler` — la forma que
`make:job` emitía antes de generar un job de verdad.

```bash
cargo run -- make:scheduled NightlySweep
```

Arráncala desde un binario worker (`make:worker`): `main.rs` no tiene pool, y
el código antes de `Cli::run()` se ejecutaría con cada verbo de la CLI.

### `make:worker <Name>`

Genera un binario de worker independiente para `src/bin/` — un proceso que vacía
la cola de trabajos y no sirve HTTP. Ejecútalo junto al proceso web, o como su
propio contenedor.

La forma es corta y fácil de escribir mal de un modo que solo aparece en
producción: un worker que espera `tokio::signal::ctrl_c()` atiende SIGINT pero
**no** SIGTERM, que es lo que envían `docker stop`, Kubernetes y systemd.
Entonces el vaciado nunca se ejecuta, el contenedor muere al agotarse su periodo
de gracia, y los trabajos en vuelo se pierden sin que se registre nada. El worker
generado espera `server::shutdown::shutdown_signal()`, que atiende ambas señales.

```bash
cargo run -- make:worker JobsWorker
```

### `make:notification <Name>`

Genera una estructura de notificación que construye un correo electrónico.

```bash
cargo run -- make:notification WelcomeEmail
```

### `make:middleware <Name>`

Genera una función de middleware — código que se ejecuta antes y después de cada
request (comprobaciones de auth, logging, etc.). «axum» es el framework web
sobre el que está construido **Rustango**, así que el stub coincide con la forma
del middleware de axum.

```bash
cargo run -- make:middleware AuditLog
```

### `make:test <Name>`

Genera un test de integración en `tests/` que usa `TestClient` para hacer
requests contra tu app.

```bash
cargo run -- make:test post_smoke
```

---

## Utilidades de base de datos

### `db:info`

Muestra con qué base de datos está configurada esta build para hablar, sin
conectarse. Imprime la versión del framework, qué drivers de base de datos
(características de Cargo `postgres`/`mysql`/`sqlite`) están compilados, la URL de conexión
con la contraseña oculta y el backend detectado. Como nunca abre una conexión,
resulta práctico en CI o contenedores donde la base de datos aún no está
levantada pero quieres confirmar que la configuración es correcta.

```bash
cargo run -- db:info
```

### `db:dump [--out <path>] [--data-only|--schema-only] [--no-owner]`

Respalda una base de datos **PostgreSQL** ejecutando `pg_dump` contra `DATABASE_URL`; no hay forma para MySQL ni SQLite, usa la herramienta de dump de esa base.
Por defecto el SQL va a stdout (para que puedas
canalizarlo); pasa `--out <path>` (`-o`) para escribir un archivo en su lugar.
`--data-only` y `--schema-only` se corresponden directamente con los flags de
`pg_dump`, y `--no-owner` omite las líneas OWNER. Necesitas `pg_dump` instalado
y en tu `PATH`.

```bash
cargo run -- db:dump > backups/before-migrate.sql    # stdout → file
cargo run -- db:dump --out backups/before-migrate.sql
```

La línea de estado `running: pg_dump …` va a **stderr**, así que se queda
fuera de la redirección y fuera de una tubería. Las versiones antiguas
la enviaban a stdout, lo que la dejaba en la primera línea del archivo `.sql`.

### `db:restore <path> [--clean --yes]`

Carga un archivo de dump de vuelta en tu base de datos PostgreSQL — la contraparte de
`db:dump`. Pasa el archivo por `psql` contra `DATABASE_URL` con
`ON_ERROR_STOP=1` en una sola transacción, de modo que se detiene ante el primer
error y no carga nada. Añade `--clean --yes` para borrar primero el esquema
existente (antepone `DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public;`)
para que la restauración aterrice en una base de datos vacía; una carga fallida
deshace el borrado. Con `--clean` el dump debe ser un archivo regular no vacío,
comprobado antes de ejecutar nada; sin `--clean` también lee una tubería. Un
proyecto con tenancy rechaza `--clean`, porque `public` contiene el registro.
Necesitas `psql` en tu `PATH`.

```bash
cargo run -- db:restore backups/before-migrate.sql
cargo run -- db:restore backups/before-migrate.sql --clean --yes
```

### `prune [--batch <N>]`

Borra filas viejas que ya no necesitas. Cada modelo dice cuáles de sus filas son viejas:

```rust
use rustango::orm::prunable::Prunable;
use rustango::query::QuerySet;

impl Prunable for Visit {
    fn prune_queryset() -> QuerySet<Self> {
        let month_ago = chrono::Utc::now() - chrono::Duration::days(30);
        Visit::objects().filter("seen_at__lt", month_ago)
    }
}
rustango::register_prunable!(Visit);
```

```bash
cargo run -- prune --pretend       # solo cuenta, no borra nada
cargo run -- prune --batch 5000    # borra 5000 filas cada vez
```

```text
prune: deleted 12000 row(s):
  - visit: 12000 row(s)
```

Sin `--batch`, cada modelo es **un** `DELETE`. Para tablas pequeñas está bien. En una tabla grande mantiene sus
bloqueos mucho tiempo, y las peticiones esperan. `--batch 5000` es como llevar cajas en muchos viajes
pequeños: borra 5000 filas, confirma y toma las 5000 siguientes, en orden de clave primaria, hasta que no
queda ninguna fila vieja.

| Opción | Qué hace |
|---|---|
| `--model <table>` | Solo esta tabla. Se puede repetir |
| `--except <table>` | Esta tabla no. Se puede repetir; gana a `--model` |
| `--batch <N>` | Como mucho N filas por `DELETE`, desde 1. Por defecto: todas en uno |
| `--pretend` | Cuenta las filas, no borra nada |
| `--tenant <slug>` / `--registry` **T** | Un tenant, o solo el registro |

Bueno saber:

- `prune_queryset` se pregunta una vez por ejecución. Las filas que envejecen mientras tanto esperan a la
  siguiente. Su propio `order_by` y `limit` valen para toda la ejecución, no para cada lote.
- Ctrl-C o SIGTERM detiene una ejecución por lotes tras el lote en curso. Dice cuánto borró y termina con un
  error. Lo borrado sigue borrado; ejecútala otra vez para el resto.
- Un error (como una fila a la que otra tabla aún apunta) detiene la ejecución y dice cuántas filas se
  borraron antes.
- Los lotes necesitan un modelo con una sola columna de clave primaria. Con una clave compuesta, `--batch` es
  un error.
- Un modelo [auditado](admin.md) escribe una fila de auditoría por fila borrada, también por lotes.

Desde el código, por ejemplo en un job nocturno:

```rust
use rustango::orm::prunable::{prune_all, PruneOptions};
use std::num::NonZeroU32;

let opts = PruneOptions::default().with_batch(NonZeroU32::new(5000));
let reports = prune_all(&pool, &opts).await?;
```

`prune_each_batch` hace lo mismo y te llama después de cada lote, para que registres el avance o pares a
tiempo. Con muchos tenants, mira los [barridos programados](jobs.md#barridos-programados-con-multi-tenancy).

---

## Comandos del sistema

### `version` / `--version`

Imprime la versión del framework **Rustango**.

```bash
$ cargo run -- version
rustango 0.99.0
```

### `about`

Imprime una instantánea de tu entorno: versión del framework, modelos y apps
registrados, si la base de datos es accesible, y variables de entorno clave.
Incluye esto en los tickets de soporte cuando algo va mal.

```bash
$ cargo run -- about
rustango
  version:        0.99.0
  models:         3 registered
  apps:           1 (blog)
  RUSTANGO_ENV:   local
  DATABASE_URL:   postgres://***@localhost:5433/myblog
  db_connect:     ok
```

### `check [--deploy]`

Ejecuta comprobaciones de salud en tu proyecto.
Añade `--deploy` para las comprobaciones más estrictas de preparación para
producción.

**Comprobaciones siempre activas:**
- ≥ 1 modelo registrado vía `inventory`
- BD accesible (`SELECT 1`)
- Modelos registrados pero **ninguna** migración en disco (no compara recuentos — un directorio `migrations/` existente se reporta como info, sea cual sea el número)
- Migraciones que el ledger aún no aplicó. En un proyecto tenancy: los archivos del registro contra el registro, los de tenant contra el ledger de cada tenant activo (se nombran los tenants atrasados, diez completos), carpetas `<app>/migrations/` incluidas. Se leen ocho tenants a la vez, cada uno 5 s como máximo; uno más lento se informa como ilegible. `check --no-tenants` omite los ledgers de los tenants. Los pasos del framework en `system/migrations/` también se comparan con el ledger del sistema (en tenancy, los del registro contra el registro)

**Con `--deploy`:**
- `RUSTANGO_ENV` es `prod` o `production`
- `RUSTANGO_SESSION_SECRET` establecido y decodificable a una clave de ≥ 32 bytes, la misma comprobación que aplica el runtime (la clave HMAC para
  cookies + JWTs; el framework nunca lee `SECRET_KEY`)
- `DATABASE_URL` establecido
- `RUSTANGO_APEX_DOMAIN` establecido — el aviso salta en **todos** los proyectos cuando falta o es `localhost`, y así lo dice; los proyectos de un solo tenant pueden ignorarlo
- `DATABASE_URL` apuntando a `localhost` / `127.0.0.1` (aviso — en producción suele ser un host gestionado)
- `RUSTANGO_BIND` empezando por `127.0.0.1` (aviso — solo loopback no acepta tráfico externo)
- Una auditoría del nivel de settings sobre tu TOML, señalando valores de desarrollo dejados en un nivel de producción (requiere la característica `config`)
- `Meta.required_db_vendor` / `required_db_features` de cada modelo registrado, comprobados contra el dialecto realmente conectado

```bash
$ cargo run -- check --deploy
running rustango system check (deploy mode)...
  [info]    3 models registered via inventory
  [info]    database reachable
  [info]    4 migration(s) on disk
  [info]    RUSTANGO_ENV is set to a production value
  [info]    RUSTANGO_SESSION_SECRET decodes to a valid ≥32-byte key
  [info]    DATABASE_URL set
  [info]    RUSTANGO_APEX_DOMAIN set to a non-localhost value
all checks passed
```

Termina con un código distinto de cero si falla cualquier comprobación de nivel
de error. Las advertencias por sí solas no provocan un fallo.

`check --settings` no necesita base de datos. Imprime cada clave de
ajustes con el origen de su valor (una variable de entorno propia,
`RUSTANGO__SECTION__KEY`, un archivo de ajustes o el valor por defecto),
el valor salvo si es un secreto, las claves que nada lee y una URL de base
de datos que falte o no sea válida. Lee `config/` para el nivel de
`RUSTANGO_ENV`, que puede diferir de los ajustes que la app pasa a
`with_settings`.

`check --templates` tampoco necesita base de datos. Carga las plantillas
integradas y cada archivo bajo `templates/` (y el directorio `[errors] templates`),
o cada `--dir <path>` que indiques, como hace `html_tera_from_glob`. Cada error de
sintaxis y cada filtro, función, test o plantilla incluida desconocidos se imprime
con su archivo y línea, y el comando termina con código distinto de cero, así que
encaja en un paso de CI. Conoce los filtros de rustango, las etiquetas `translate`
de i18n, `asset_url` / `asset_integrity` y los que registres con
`register_template_filter!` / `register_template_function!`; uno que añadas a mano
con `tera.register_filter` se informa como desconocido.

```bash
cargo run -- check --templates --dir templates --dir email_templates
```

### `docs`

Abre la documentación de **Rustango** (<https://docs.rs/rustango>) en tu
navegador. Siempre imprime también la URL, de modo que sigue funcionando en un
servidor sin interfaz gráfica.

```bash
cargo run -- docs
```

### `--help` / `help`

Lista cada comando con una descripción de una línea. En modo tenancy, también se
añaden los comandos multi-tenant listados abajo.

---

## Comandos de tenancy

Estos comandos existen solo en proyectos multi-tenant (una app que sirve a
muchos clientes/orgs aislados). Aparecen solo cuando el proyecto se compila con
`features = ["tenancy"]` Y `Cli::new()` se encadena con `.tenancy()`.

Todo lo que puede hacer la consola de operador lo pueden hacer también estos
comandos — para que una acción pueda ejecutarse en un hook de despliegue, en
un cron o en una máquina donde nadie puede abrir un navegador.

### `menu` / `actions`

Hay más de cuarenta verbos de tenancy. `--help` te dice que existen; el menú
te ayuda a ejecutar uno que nunca has ejecutado.

```bash
cargo run -- menu
```

```text
  rustango manage — pick an action

  TENANTS
     1) list-tenants             every tenant in the registry
     2) create-tenant            provision a new tenant
     3) edit-tenant              change routing and display config
     …
  HOSTNAMES
     7) list-hosts               every hostname a tenant answers on
     …
     q  quit
     ?  every other verb: cargo run -- --help
```

Elige un número (o escribe el verbo) y solo te pregunta lo que el verbo no
preguntará por sí mismo, muestra la línea de comandos que está a punto de
ejecutar, la ejecuta y vuelve para la siguiente acción. Pasa por el mismo
dispatcher que los flags, así que no puede desviarse de ellos.

Relacionado pero distinto: [`wizard`](#wizard--init) es una puesta en marcha
única; `menu` es la lista permanente de lo que puedes hacer después.

### `wizard` / `init`

Lleva un proyecto recién creado desde «acabo de generarlo» hasta un tenant
funcionando, un operador y un superusuario de tenant. Cada paso es opcional
— pulsa `n` para saltarte uno.

```bash
cargo run -- wizard
```

### `init-tenancy`

**No-op — conservado por compatibilidad.** El framework ya no incluye
migraciones de bootstrap construidas a mano. Sus propias tablas
(`rustango_orgs`, `rustango_operators`, `rustango_users`, roles/permisos, …) vienen
dentro del binario en el motor v2, y `dbmigrate apply` las ejecuta primero. En el
motor v1 se generan en `system/migrations/` a partir de los modelos compilados y
las aplican [`migrate`](#migrate) / [`migrate-registry`](#migrate-registry).

```bash
cargo run -- init-tenancy   # does nothing now; kept so old scripts don't break
```

Las versiones más antiguas escribían aquí `0001_rustango_*_initial.json`; ese
flujo codificado a mano ya no existe. **Para aprovisionar, simplemente ejecuta
`cargo run -- dbmigrate apply`** (motor v1: `migrate`). Un modelo de usuario personalizado
(declarado sobre `rustango_users`) fluye por las mismas `system/migrations/` generadas
— consulta [Modelo de usuario personalizado](#modelo-de-usuario-personalizado-columnas-extra-en-rustango_users).

### `migrate-registry`

Solo motor v1; en el motor v2, `dbmigrate apply` ejecuta primero la cadena del registro.
Aplica solo las migraciones de registry — las tablas compartidas entre tenants.
El registry contiene `rustango_orgs` y `rustango_operators` más cualquier tabla
con scope de registry que definas. Las tablas de tenant quedan intactas.

```bash
cargo run -- migrate-registry
```

`--dry-run` muestra el SQL que se ejecutaría y no cambia nada.

```bash
cargo run -- migrate-registry --dry-run
```

### `migrate-tenants`

Solo motor v1; en el motor v2, `dbmigrate apply` migra todos los tenants, también los inactivos
(`--active-only` los deja fuera).
Aplica las migraciones de tenant a cada tenant activo, uno tras otro. Cada
tenant usa su propia conexión (su propio esquema o base de datos), y si un tenant
falla, el resto se ejecuta igualmente — el comando informa del resultado por
tenant al final.

```bash
cargo run -- migrate-tenants
```

Para el caso común, un `migrate` simple ya hace primero el registry, luego los
tenants — recurre a `migrate-tenants` solo cuando necesites ese paso por sí solo.

### `runserver` / `run-server`

Arranca el servidor web multi-tenant. En un proyecto
de tenancy esto es lo mismo que un `cargo run` pelado; la forma con nombre existe
para que los binarios personalizados que parsean sus propios argumentos aún
puedan activarlo.

```bash
cargo run                        # implicit
cargo run -- runserver           # explicit
```

`--bind <addr>` gana a `RUSTANGO_BIND` y `[server] bind`; en un proyecto tenancy, `--apex <domain>` gana a `RUSTANGO_APEX_DOMAIN` y `[tenancy] apex_domain`. `--no-scheduler` deja apagado el planificador de `Cli::scheduler`. Cualquier otro flag se rechaza. El servidor registra en INFO la dirección en la que escucha.

Con SIGTERM deja de aceptar conexiones y da a las abiertas
`[server] shutdown_timeout_secs` (20 por defecto) para terminar; luego cierra el
resto. Un WebSocket de `WsHub` recibe Close 1001 y un stream SSE envuelto en
`Shutdown::cut` termina; el long-poll y otros streams llegan hasta el plazo. Las
ejecuciones de aprovisionamiento
y migración que un proceso detenido dejó en `running` más de una hora se marcan
como fallidas en el siguiente arranque, y un reintento del webhook con el mismo
`event_id` se ejecuta de nuevo.

`[migrate] boot` (`RUSTANGO__MIGRATE__BOOT`) o `Cli::migrate_on_boot(..)` dice qué
hace `runserver` con las migraciones al arrancar:

| Modo | Qué hace el arranque |
|---|---|
| `"migrate"` (por defecto) | Aplica las migraciones pendientes y luego sirve. |
| `"wait"` | Solo motor v2. Nunca migra. Responde 200 en `/health` y 503 en `/ready` hasta que la base, cada base configurada a la que apunta un archivo `database` y, con tenancy, el registro y cada tenant tengan todas las migraciones de este binario; luego abre. |
| `"off"` | Ni migra ni espera. |

`[server] migrate_on_boot = false` sigue significando `"off"`; si las dos claves
están puestas, el arranque se niega. Use `"wait"` cuando un Job de Kubernetes o un
initContainer ejecuta `manage dbmigrate apply` y los pods de la app solo esperan.

Un proyecto con motor v2 escucha primero: `/health` responde 200, y `/ready` y
cualquier otra ruta 503 con `Retry-After`, hasta que el arranque haya migrado (en
modo `wait`: hasta que otro proceso lo haya hecho). Una réplica que encuentra el
bloqueo de migración en manos de otra ejecución espera mientras el heartbeat del
dueño sea reciente, y termina solo cuando es más antiguo que
`[migrate] boot_stale_after_secs` (120 s). El servidor tenancy ejecuta la flota al
arrancar igual: el registro y luego cada tenant. El arranque se niega, y nunca
vuelve al motor v1, cuando falta el directorio de migraciones mientras la base
tiene un ledger del motor v2, otras carpetas de app tienen archivos v2, o
`[migrate] engine = "v2"` lo dice. El arranque no crea ningún directorio, así que
una imagen de solo lectura funciona.

Un `runserver` del motor v1 de una sola base aplica las migraciones pendientes
antes de escuchar y dispara `pre_migrate` / `post_migrate` como `migrate`. Espera
hasta `[server] migrate_lock_timeout_secs` (300 por defecto) el bloqueo de otra
ejecución y luego termina. Un servidor tenancy del motor v1 nunca migra al
arrancar; ejecute `migrate` usted mismo.

En un despliegue gradual con varias réplicas, ejecute `manage dbmigrate apply`
(motor v1: `migrate`) una vez como job previo al despliegue y arranque los pods
con `"wait"` (o `"off"`), para que ningún pod migre mientras los antiguos siguen
sirviendo. [Desplegar en Kubernetes](deploying-kubernetes.md) describe el Job, las
sondas y el orden del despliegue.

#### Códigos de salida

`manage dbmigrate apply`, `down` y la flota terminan con un código por resultado
(`rustango::migrate::MigrateExit`). Un `main` generado devuelve
`rustango::manage::exit_code(&*e)`; un `main` más antiguo que devuelve
`ExitCode::FAILURE` termina con 1 ante cualquier error.

| Código | Significado | Qué hacer |
|---|---|---|
| 0 | Todo aplicado. | Nada. |
| 1 | Cualquier otro error. | Leer el log. |
| 65 | Rechazado, o entrada no válida. | Corregir los archivos o las opciones; repetir no cambia nada. |
| 69 | Se perdió el bloqueo de migración, la espera expiró, o su dueño está colgado. | Reintentar. |
| 75 | Parado con trabajo pendiente: SIGTERM, `--max-duration`, `max_batches_per_run`. | Ejecutar de nuevo; reanuda. |

Un Job los lee en su `podFailurePolicy`: vea [Desplegar en Kubernetes](deploying-kubernetes.md#códigos-de-salida).

### `run-workers`

Ejecuta lo que registran `Cli::jobs` y `Cli::scheduler` (base única) o `Cli::tenant_jobs` (tenancy), sin
listener HTTP. Espera las migraciones como `[migrate] boot = "wait"` (motor v2;
`"off"` se salta la espera), nunca las aplica y se detiene con SIGTERM.
`--probe-addr <addr>` responde allí a `/health` y `/ready`, para Kubernetes. Ver [Trabajos](jobs.md#run-workers-el-mismo-binario-sin-http).

```bash
cargo run -- run-workers
```

### `create-tenant <slug> [options]`

Configura un nuevo tenant (cliente/org) y le aplica las migraciones de tenant. El
`<slug>` es su identificador corto. **No** es seguro volver a ejecutarlo: llamarlo de
nuevo sobre un slug existente se rechaza de entrada con ``tenant slug
`<slug>` already exists`` (`tenancy::provision::provision_tenant`), antes de hacer nada más.

```bash
cargo run -- create-tenant acme --display-name "ACME Corp"
cargo run -- create-tenant beta --mode database --database-url postgres://...
cargo run -- create-tenant gamma --mode database --server main
```

| Flag | Descripción |
|---|---|
| `--display-name <name>` | Etiqueta legible por humanos que se muestra en las barras laterales del admin |
| `--mode schema \| database` | Modo de almacenamiento (por defecto: schema, o database si se da `--database-url` o `--server`) |
| `--database-url <url>` | Una base de datos existente para el tenant |
| `--server <name>` | Crea en su lugar la base de datos en este [servidor guardado](#servidores-de-bases-de-datos) |
| `--host-pattern <pattern>` | Anula el patrón de host usado por `SubdomainResolver` |
| `--no-migrate` | Omite aplicar las migraciones con scope de tenant tras el aprovisionamiento |
| `--backend postgres \| mysql \| sqlite` | Debe ser el backend del registro, que es el valor por defecto |
| `--schema-name <s>` | Sobrescribe el nombre de esquema generado en modo esquema |
| `--port <n>` | Puerto en los enlaces del tenant; solo, no enruta nada (ver abajo) |
| `--path-prefix <s>` | Prefijo de ruta bajo el que el tenant es accesible, para el enrutado |
| `--admin-email <e>` / `--admin-username <u>` | Crea el primer superusuario del tenant (ver **Primer administrador** arriba) |
| `--resume` | Termina un tenant que una ejecución anterior dejó inactivo porque fallaron sus migraciones; repite las mismas opciones |

Si fallan las migraciones del tenant, `create-tenant` termina con un código
distinto de cero y el tenant queda inactivo. Corrige la migración y vuelve a
ejecutar el mismo comando con `--resume`: migra y activa ese tenant.

Cada modo comprueba sus permisos antes de crear nada y, cuando falta uno, lo
nombra e imprime las sentencias que lo arreglan: el modo schema necesita el
`CREATE` del login del registro sobre la base de datos del registro, `--server`
necesita los permisos de administración descritos abajo, `--database-url` no
necesita ninguno. Ver [Permisos](tenant-databases.md#permisos). Con
`[tenancy.schema_aliases]`, `--database-url` comprueba también que el login
puede migrar cada hermana, e imprime el `GRANT` de cada una que no puede usar;
ver [Notas sobre MySQL](tenant-databases.md#notas-sobre-mysql).

Con `--server`, primero se comprueban los permisos de administración del
servidor; luego se crea una base de datos con exactamente el nombre del slug y
su propio login (contraseña derivada de `RUSTANGO_TENANT_ROLE_SECRET`, con permisos solo sobre esa base de
datos); SQLite crea `<dir>/<slug>.db`. Una base de datos existente con ese
nombre se rechaza, nunca se reutiliza. Después, el login nuevo debe poder
iniciar sesión (una regla de pg_hba o una cuenta MySQL que lo tape falla aquí).
En MySQL la base de datos copia la collation utf8mb4 del registro. La URL del
tenant se guarda sellada y la base de datos queda registrada en
`rustango_tenant_databases`. Si falla el registro, la migración o la
activación, la base de datos, el login y la fila del tenant nuevos se eliminan
de nuevo, así que basta con volver a ejecutar el mismo comando. Si esa
eliminación falla, el tenant inactivo y su registro se quedan: un reintento que
reanuda (webhook, `create_tenant_if_missing`) lo migra en su sitio. El registro
se escribe antes del `CREATE`, así que una ejecución interrumpida a medias deja
una base de datos que rustango puede encontrar: un reintento pasados diez
minutos la elimina y empieza de nuevo, y rechaza una base de datos que no puede
demostrar que creó.

### `edit-tenant <slug> [options]`

Cambia la configuración de enrutado y de presentación de un tenant — los
mismos campos que ofrece la página de edición de la consola de operador.

```bash
cargo run -- edit-tenant acme --host-pattern shop.example.com
cargo run -- edit-tenant acme --display-name "ACME Inc" --deactivate
cargo run -- edit-tenant acme --clear host-pattern
```

| Flag | Descripción |
|---|---|
| `--display-name <name>` | Etiqueta legible por humanos |
| `--host-pattern <host>` | Nombre de host desnudo al que responde el tenant |
| `--path-prefix <path>` | Un segmento con barra inicial, p. ej. `/acme` |
| `--port <n>` | Puerto en los enlaces del tenant |
| `--database-url <url>` | Rota la URL de conexión del tenant |
| `--activate` / `--deactivate` | Pone el tenant en servicio o fuera de servicio |
| `--clear <field>` | Vacía `host-pattern`, `path-prefix` o `port` |

**Solo se tocan los campos que nombras.** «Dejar como está» y «vaciarlo» son
instrucciones distintas — para eso está `--clear`, que evita depender de
`--host-pattern ""`, que algunas shells y runners de CI se comen.

Los valores se validan como los valida `create-tenant`: un patrón de host que
lleve puerto, o un prefijo de ruta que el resolver nunca podría producir, se
rechaza en lugar de guardarse para luego no emparejar nunca en silencio.

Un tenant necesita un host o un prefijo de ruta. El servidor integrado no
enruta por puerto, así que se rechaza una edición que deja solo un puerto, y
también una creación solo con puerto si no hay apex; con apex, la creación
recibe el host por defecto `<slug>.<apex>`. Para enrutar por puerto, monta tu
propia cadena de resolvers con `PortResolver` y sirve tu propio router con un
listener por puerto (el builder del servidor no tiene hook para ello), y luego
define `RUSTANGO_TENANT_PORT_ROUTING=1`.

Rotar `--database-url` cambia la URL guardada. Cada servidor cambia en 30 s,
cuando se refresca su caché de tenants; los demás cambios dejan en paz las
conexiones calientes. Un secreto rotado tras la **misma** referencia (vault,
variable de entorno) no cambia nada guardado: reinicia los servidores o
invalida el pool del tenant en cada uno.

### `test-tenant-connection <url> [flags]`

Sondea una URL de base de datos antes de comprometerte con ella — conecta y,
por defecto, escribe y revierte, así que una credencial de solo lectura se
detecta aquí y no en la primera petición del tenant.

```bash
cargo run -- test-tenant-connection postgres://user:pw@host/db
cargo run -- test-tenant-connection "$URL" --no-write-probe --timeout 5
```

### `drop-tenant <slug> [--confirm <slug>]`

Desactiva un tenant estableciendo `active = false`. Esta es la opción suave y
reversible — los datos del tenant permanecen en disco, y reactívalo con
`edit-tenant <slug> --activate`. Volver a ejecutar `create-tenant` **no**
funciona: la fila `Org` sigue existiendo, así que el slug se rechaza por duplicado. Cuando no estás ejecutando de forma
interactiva (sin terminal adjunto), debes pasar `--confirm <slug>` con el slug
tecleado de nuevo para confirmar.

```bash
cargo run -- drop-tenant acme --confirm acme
```

### `purge-tenant <slug> [--confirm <slug>] [--purge-database]`

**Elimina un tenant permanentemente.** Borra el esquema del tenant y elimina su
fila de `rustango_orgs`, sin deshacer posible. Cuando no estás ejecutando de
forma interactiva (sin terminal adjunto), debes pasar `--confirm <slug>` con el
slug tecleado de nuevo. Para los tenants en modo database, el comando **se niega
por completo** salvo que también pases `--purge-database` — no
borra la fila `Org` dejando la base, no hace absolutamente nada.

```bash
cargo run -- purge-tenant acme --confirm acme
cargo run -- purge-tenant beta --confirm beta --purge-database   # database-mode: also DROP DATABASE
```

Con varios servidores, desactiva primero (`drop-tenant`) y espera 30 s. Un
servidor cuya caché aún tiene un tenant en modo schema mantiene
su pool hasta que la caché se refresca; al borrar el schema, sus consultas
fallan, o leen `public` si una extensión (citext, por ejemplo) mantiene `public`
en su `search_path`.

Cada paso se imprime al terminar y la purga queda registrada como una ejecución
de tipo `purge` (`list-runs --kind purge`). Una base de datos que rustango creó
en un servidor guardado la elimina el administrador de ese servidor, junto con
su login y su registro; todos los rechazos se evalúan antes de cambiar nada. Ver
[Bases de datos de tenant en un servidor guardado](tenant-databases.md).

### `list-tenants`

Lista cada tenant con su modo de almacenamiento y su estado activo/inactivo.

```bash
cargo run -- list-tenants
```

### Nombres de host

Un tenant es alcanzable en su subdominio y, opcionalmente, en los nombres de
host adicionales que le vincules. Un nombre de host lleva a exactamente un
tenant.

```bash
cargo run -- list-hosts acme
cargo run -- add-host acme shop.example.com
cargo run -- set-host-enabled acme shop.example.com --off   # aparcarlo
cargo run -- remove-host acme shop.example.com
```

| Verbo | Qué hace |
|---|---|
| `list-hosts <slug>` | Todos los nombres de host del tenant, el host base primero |
| `add-host <slug> <hostname>` | Vincula uno. Se rechaza si otro tenant ya lo reclama |
| `remove-host <slug> <hostname>` | Lo desvincula |
| `set-host-enabled <slug> <hostname> --on\|--off` | Servirlo o aparcarlo |

Aparcarlo (`--off`) conserva la fila y saca el host de servicio — útil
mientras el DNS propaga, o al retirar un dominio que quizá quieras recuperar.

Los nombres de host se normalizan a la entrada (minúsculas, sin esquema, sin
puerto, sin ruta), porque el valor guardado se compara byte a byte con la
cabecera `Host`. Los verbos muestran lo que se **guardó**, no lo que
escribiste.

El **host base** viene del `host_pattern` del tenant y no tiene fila propia,
así que no puede quitarse aquí — cámbialo con
[`edit-tenant --host-pattern`](#edit-tenant-slug-options). Deliberadamente no
hay `rename-host`: quita y vuelve a añadir, para que el cambio llegue también
a los demás pods en ejecución.

### `migrate-tenant-storage`

Mueve un tenant entre un esquema de la base compartida y una base de datos propia. Piensa en una mudanza: las cajas van primero y el piso viejo se queda hasta que entregas las llaves. Es solo para Postgres y llama a `pg_dump` y `psql`, así que ambos deben estar en el `PATH`.

```bash
cargo run -- migrate-tenant-storage acme --to database --database-url "$NEW_DB_URL" --dry-run
```

| Flag | Qué hace |
|---|---|
| `--database-url <s>` | La base de datos de destino. Obligatoria con `--to database`, rechazada con `--to schema`. Debe existir ya |
| `--schema-name <s>` | El nombre del nuevo esquema. Solo con `--to schema` |
| `--allow-extension <name>` | Deja que el traslado cree esta extensión no confiable. Repítelo para más |
| `--drain-secs <n>` | Segundos de espera tras apagar el tenant, para que los servidores dejen de escribir. Por defecto: la vida de la caché de tenants |
| `--dry-run` | Comprueba todo e imprime el plan. No cambia nada |

El tenant queda apagado durante el traslado y vuelve a encenderse cuando termina, falla o se cancela. Si el proceso muere, ejecuta `edit-tenant <slug> --activate`. El esquema o la base de datos antiguos **no** se borran: hazlo a mano cuando el lado nuevo esté sano.

### Servidores de bases de datos

Guarda una vez el login de administración de un servidor, para crear en él
bases de datos de tenants sin SQL. El backend es el del registro.

```bash
cargo run -- add-db-server main --host db.internal --user admin --tls require
cargo run -- test-db-server main
cargo run -- list-db-servers
cargo run -- edit-db-server main --port 6432
cargo run -- remove-db-server main
```

| Verbo | Qué hace |
|---|---|
| `add-db-server <name> --host <h> [--port <n>] --user <u> [--tls <mode>] [--maintenance-db <db>] [--inactive]` | Guarda un servidor. SQLite: `--sqlite-dir <dir>` en su lugar. `--inactive` lo guarda desactivado. |
| `list-db-servers` | Todos los servidores guardados, sin secretos |
| `test-db-server <name>` | Inicia sesión y muestra la versión y los permisos del login de administración, una línea por cada uno; falla nombrando lo que falta y el `GRANT` que hay que ejecutar |
| `edit-db-server <name> [mismos flags] [--prompt-password \| --clear-password] [--on\|--off]` | Cambia un servidor; `none` vacía `--tls` o `--maintenance-db` |
| `remove-db-server <name>` | Lo borra; se rechaza mientras la base de un tenant esté en él |

La contraseña se pide sin eco, o se lee de la variable indicada con
`--password-env <VAR>`; `--no-password` no guarda ninguna. Nunca viene de argv
ni se imprime. Se guarda sellada, así que `RUSTANGO_SECRET_KEY` debe estar
definida. `--tls` acepta `disable`, `prefer`, `require`, `verify-ca` o
`verify-full`; un servidor nuevo recibe `require` salvo que pases otro.
`edit-db-server --prompt-password` conserva la contraseña guardada ante una
respuesta vacía. Borrar se rechaza mientras la URL de un tenant apunte al
servidor, o no se pueda resolver o interpretar. Los hosts se comparan ignorando
mayúsculas, los corchetes de IPv6 y un punto final; `localhost` y `127.0.0.1`
cuentan como hosts distintos. `reseal-tenant-secrets` también vuelve a sellar
las contraseñas de los servidores.

### `create-operator <username> --password <pwd>`

Crea un operador — un admin global que puede gestionar cada tenant desde una
consola entre tenants. Los operadores viven en el registry compartido, no dentro
de un tenant concreto.

```bash
cargo run -- create-operator admin --password correct-horse-42
cargo run -- create-operator admin --generate     # mostrar una aleatoria en su lugar
```

Omite `--password` en un terminal y la pedirá sin eco.

### `list-operators`

Cada operador, con si está activo y cuándo se creó, más un recuento de
cuántos siguen activos.

```bash
cargo run -- list-operators
```

### `set-operator-active <username> --on|--off`

Corta o restablece el acceso de un operador. La fila se mantiene en ambos
casos, así que «¿quién hizo esto?» sigue resolviéndose más tarde — y la
consola la relee en **cada** petición, de modo que una desactivación surte
efecto en su siguiente clic y no cuando caduque la cookie.

```bash
cargo run -- set-operator-active grace --off   # salida de un compañero
cargo run -- set-operator-active grace --on
```

Dos cosas que rechaza, por la misma razón que las rechaza la consola:

- **Desactivar al último operador activo.** Eso deja a todo el mundo fuera de
  la consola, y solo una shell sobre el registry podría deshacerlo.
- **Desactivarte a ti mismo**, cuando la petición viene de la consola. La CLI
  no tiene sesión de la que dejarse fuera, así que allí solo aplica la
  primera regla.

La dirección es obligatoria — adivinar retiraría un acceso o lo concedería, y
ambas cosas están mal si ocurren en silencio. Fijar el estado que ya tiene se
informa y tiene éxito, para que un script de aprovisionamiento reejecutado no
se ponga en rojo.

### `create-user <tenant> <username> --password <pwd> [--superuser]`

Crea un usuario dentro de un tenant — con `--superuser`, también un
administrador, pero siempre limitado a un solo tenant. En lugar de `--password`
puedes pasar `--password-stdin` o `--generate` (imprime una aleatoria); omite
los tres en un terminal y te la pide. La contraseña debe cumplir las mismas
reglas que los formularios web: al menos 12 caracteres, un dígito o un
símbolo, y no ser una contraseña débil conocida. `--skip-validation` se las
salta. No hay flag `--staff`.

```bash
cargo run -- create-user acme alice --password Hunter2-alice-pw --superuser
```

`--superuser` establece `is_superuser = true` para ese usuario dentro del
tenant. Eso lo convierte en admin del tenant (acceso de escritura completo en el
admin del tenant), pero nunca otorga acceso a la consola de operador entre
tenants.

`--email <e>` guarda el email del usuario. Con
`[auth] login_field = "email"` los usuarios inician sesión con él, así que da
uno a cada usuario; el comando indica con qué campo inicia sesión el usuario.

### `create-role <tenant> <name>`

Crea un rol (un paquete con nombre de permisos) dentro
de un tenant. El rol es gestionado: los seeds y los mapas de roles SSO pueden
usarlo por su nombre.

```bash
cargo run -- create-role acme editor
```

### `adopt-role <tenant> <name>`

Marca un rol existente como gestionado, para que los seeds y los mapas de
roles SSO puedan usarlo por su nombre. Tras actualizar desde una versión sin
`managed`, ejecútalo una vez por cada rol que nombren.

```bash
cargo run -- adopt-role acme editor
```

### `clear-builtin-grants <tenant>`

Vacía las tablas de concesión del framework (en una base única: `clear-builtin-grants`, sin tenant) mientras `GrantSource::replace`
está definido: entonces no conceden nada. Cada fila eliminada queda auditada.
`check --deploy` nombra los tenants que lo necesitan.

```bash
cargo run -- clear-builtin-grants acme
```

### `list-roles <tenant>`

Lista los roles definidos en un tenant dado.

```bash
cargo run -- list-roles acme
```

### `assign-role <tenant> <username> <role>`

Otorga a un usuario uno de los roles del tenant.

```bash
cargo run -- assign-role acme alice editor
```

### `revoke-role <tenant> <username> <role>`

Elimina un rol de un usuario — lo inverso de `assign-role`.

```bash
cargo run -- revoke-role acme alice editor
```

### `grant-perm <tenant> <role-name|username> <codename> [--role]`

Otorga un único permiso. Por defecto, el segundo argumento es un **nombre de
usuario**, así que el permiso va directamente a ese usuario; añade `--role` para
otorgarlo a un rol en su lugar. Los codenames de modelo usan el formato
`<table>.<action>` (`posts.add`, `posts.change`, `posts.delete`,
`posts.view`). `migrate` crea estos cuatro para cada modelo; excluye un modelo
con `#[rustango(permissions = false)]`.

```bash
cargo run -- grant-perm acme alice posts.change           # grant to user alice
cargo run -- grant-perm acme editor posts.change --role   # grant to role editor
```

### `revoke-perm <tenant> <role-name|username> <codename> [--role]`

Elimina un permiso — lo inverso de `grant-perm`. Apunta a un usuario por
defecto; añade `--role` para revocarlo de un rol en su lugar.

```bash
cargo run -- revoke-perm acme alice posts.change
cargo run -- revoke-perm acme editor posts.change --role
```

### `create-api-key <tenant> <username> [--label <s>]`

Emite una clave de API para un usuario de tenant. El token completo se imprime
**una vez** y nunca más — cópialo ahora, porque solo se almacenan su prefijo y
un hash.

```bash
cargo run -- create-api-key acme alice --label "ci-bot"
```

### `audit-cleanup`

Poda las entradas antiguas del registro de auditoría (`rustango_audit_log`) para
que no crezca indefinidamente. Recorta por antigüedad (`--days`) o por cantidad
(`--keep-last`), y opcionalmente limítalo a un tenant. Sin ninguno de los dos
flags borra las entradas más antiguas que `[audit] retention_days`, y falla si
no está definido.

```bash
cargo run -- audit-cleanup                                 # más antiguas que [audit] retention_days
cargo run -- audit-cleanup --days 90                       # delete > 90 days old
cargo run -- audit-cleanup --keep-last 50                  # keep most recent 50 per row
cargo run -- audit-cleanup --keep-last 50 --tenant acme    # scoped
cargo run -- audit-cleanup --registry --days 90            # solo el log del registry
```

Por defecto barre el log propio del registry **y** el de cada tenant activo.
En el log del registry es donde la consola de operador anota lo que han hecho
los operadores, así que crece con el uso de la consola. Nombrar un tenant
(`--tenant`) pide ese tenant y deja el registry en paz. Un tenant roto se
informa y se cuenta en lugar de terminar el barrido.

Un proyecto de una sola base tiene el mismo verbo con `--days`, `--keep-last` y
`--yes`; recorta el único log de auditoría.

### Ver qué ha pasado

Tres verbos de solo lectura que imprimen lo que la consola renderiza — las
respuestas que necesitas durante un incidente, sin navegador ni cliente SQL.

```bash
cargo run -- list-runs                        # ejecuciones recientes de aprovisionamiento y migración
cargo run -- list-runs --kind migrate --limit 50
cargo run -- show-run 42                      # los pasos de una ejecución
cargo run -- audit-log                        # quién cambió qué, y cuándo
cargo run -- audit-log --pk acme --limit 100
```

| Verbo | Flags |
|---|---|
| `list-runs` | `--limit <n>`, `--kind provision\|migrate\|purge\|rotate_password`, `--state pending\|running\|succeeded\|failed` |
| `show-run <id>` | — |
| `audit-log` | `--limit <n>`, `--table <t>`, `--pk <v>`, `--operation <o>`, `--source <s>` |

`list-runs` muestra primero lo más reciente, y sus filtros corren dentro de la
consulta: pedir una ejecución `migrate` encuentra una aunque las más recientes
sean todas aprovisionamientos. `show-run` imprime la cabecera de la ejecución
y cada paso registrado, que es lo que te dice *dónde* ocurrió un fallo.

Los tenants creados desde la CLI también quedan registrados, marcados con
`requested_by = cli`, así que el historial cubre ambas superficies.

### `ensure-tenant-roles`

Crea o refresca el rol de login de cada tenant en modo esquema y le concede su
esquema. Ejecútalo una vez antes del tráfico cuando actualices un registro desde una
versión anterior a 0.66.0: si no, la primera petición de cada tenant configura su
rol. Necesita `CREATEROLE` en el login del registro y `RUSTANGO_TENANT_ROLE_SECRET`.
Consulta el [modo esquema](tenancy.md#modo-schema-solo-postgres).

```bash
cargo run -- ensure-tenant-roles
```

También cubre los tenants en modo base de datos: uno en su login derivado lo
recibe creado y autorizado a través de su servidor guardado; un login
compartido se lista, nunca se cambia. `--check` solo lee y sale con código
distinto de cero mientras un tenant esté compartido o sin aislar. `--adopt
--tenant <slug>` pasa un tenant a su propio login, `--rotate-generation
--tenant <slug>` le da una contraseña nueva, y `--rotate` / `--discard-old`
siguen a un `RUSTANGO_TENANT_ROLE_SECRET` nuevo: defínelo con el valor antiguo en
`RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS`, reinicia cada pod, ejecuta `--rotate`,
quita `_PREVIOUS`, reinicia, ejecuta `--discard-old`. Las contraseñas se
derivan, nunca se guardan. Un tenant SQLite no tiene login. Un login compartido
es decisión del operador: se lista, nunca se cambia ni se rechaza. En MySQL,
adopt necesita `log_bin_trust_function_creators = ON` cuando recrea triggers o
funciones. Adopt y rotate son ejecuciones registradas; un adopt conserva el SQL
original de los objetos que recrea. Ver
[el login propio de un tenant](tenant-databases.md#5-el-login-propio-de-un-tenant).

### `prewarm-pools`

Abre por adelantado una conexión para cada tenant activo en modo `database`.
Vale la pena tras un despliegue, un reinicio del registry o una rotación de
credenciales: convierte «la primera petición a cada tenant paga la conexión»
en una única espera deliberada, y saca a la luz un tenant inalcanzable antes
de que lo encuentre un usuario.

```bash
cargo run -- prewarm-pools
```

La consola de operador también tiene un botón para esto, en la lista de
tenants.

---

## Modelo de usuario personalizado (columnas extra en `rustango_users`)

Así añades tus propios campos a la tabla de usuarios. El `User` de tenant integrado
tiene diez columnas fijas: `id`, `username`, `password_hash`, un `email` único y anulable, `is_superuser`,
`active`, `created_at`, `password_changed_at`, `sessions_revoked_at`, más una
columna `data` JSONB (un blob JSON flexible) para cualquier metadato extra por
usuario. **Para la mayoría de las apps esa columna
JSONB es todo lo que necesitas** — sin migración, sin override, sin sorpresas.

Cuando quieras columnas **tipadas e indexables** en `rustango_users` en su lugar,
hay dos enfoques. No son intercambiables; elige el que encaje con dónde está tu
proyecto en su vida.

### Opción 1 — Modelo de perfil hermano con FK *(funciona en cualquier proyecto)*

Lo mejor cuando el proyecto ya existe, o cuando prefieres dejar la tabla `User`
del framework como única fuente de verdad.

```rust
#[derive(rustango::Model)]
pub struct UserProfile {
    #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>,
    #[rustango(fk = "rustango_users")] pub user_id: i64,
    #[rustango(max_length = 128, default = "''")] pub display_name: String,
    #[rustango(max_length = 64, default = "'UTC'")] pub timezone: String,
}
```

Ejecuta `cargo run -- makemigrations` y luego `cargo run -- migrate`, y tendrás
una tabla de extras tipada enlazada al usuario por clave foránea. Léela con el
ORM:

```rust
let profile = UserProfile::objects()
    .where_(UserProfile::user_id.eq(user.id.get().copied().unwrap()))
    .first(&pool).await?;            // Option<UserProfile>
```

Contrapartida: una fila extra y un JOIN en cada acceso. Ventaja: cero riesgo de
romper la auth del framework.

### Opción 2 — `Cli::user_model::<AppUser>()` *(solo greenfield)*

Usa esto solo en un proyecto nuevo donde quieras los campos extra directamente
en la propia tabla `rustango_users`. Como `AppUser` *es* el modelo
`rustango_users`, sus columnas fluyen por el motor ordinario de `makemigrations`
→ `migrate`: las tablas del framework se generan en `system/migrations/`, así
que las columnas de `AppUser` aterrizan en el `CREATE TABLE rustango_users`
generado.

**Paso 1.** Define tu modelo. Tiene que declarar cada columna requerida por el
framework exactamente (`id`, `username`, `password_hash`, `is_superuser`,
`active`, `created_at`, `data`,
`password_changed_at`, `sessions_revoked_at`), más tus extras. Cada columna extra debe permitir
`NULL` o tener un `default = "…"`.

```rust
use rustango::sql::Auto;

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "rustango_users")]
pub struct AppUser {
    #[rustango(primary_key)] pub id: Auto<i64>,
    #[rustango(max_length = 64, unique)] pub username: String,
    #[rustango(max_length = 255)] pub password_hash: String,
    pub is_superuser: bool,
    pub active: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[rustango(default = "'{}'")] pub data: serde_json::Value,
    pub password_changed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub sessions_revoked_at: Option<chrono::DateTime<chrono::Utc>>,
    // extras —
    #[rustango(max_length = 128, default = "''")] pub display_name: String,
    #[rustango(max_length = 64, default = "'UTC'")] pub timezone: String,
}
impl rustango::tenancy::TenantUserModel for AppUser {}
```

**Paso 2.** Conecta el override en `main.rs`:

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::manage::Cli::new()
        .api(my_app::urls::api())
        .tenancy()
        .user_model::<AppUser>()
        .run().await
}
```

`user_model` comprueba el modelo al arrancar y hace panic si falta una columna
requerida; declararlo sobre `rustango_users` es lo que lo selecciona.

**Paso 3.** Registra `AppUser` **en lugar del** `User` del framework — solo un
modelo puede reclamar `table = "rustango_users"`. El scaffolder no incluye JSON
de bootstrap estático (solo un `system/migrations/` vacío), así que no hay nada
que borrar; simplemente no registres también el `User` del framework.

**Paso 4.** Genera + aplica:

```bash
cargo run -- makemigrations       # generates system/migrations/ with AppUser's columns
cargo run -- migrate              # creates rustango_users with your extras
```

**Advertencias:**

- Cambiar `AppUser` más adelante es un cambio de esquema normal: vuelve a
  ejecutar `makemigrations` para emitir la migración `AddColumn`, luego
  `migrate`.
- Solo un modelo puede mapear a `rustango_users`. Registrar **ambos**, el `User`
  del framework y tu `AppUser`, hace que `makemigrations` sea ambiguo — registra
  `AppUser` solo. Esta es la razón principal por la que la Opción 2 es solo para
  proyectos nuevos; en un proyecto existente, la Opción 1 evita el problema.
- El código de auth y admin del framework lee las diez columnas núcleo por
  nombre; tus columnas extra solo son accesibles a través de
  `AppUser::objects().fetch(...)`.

`Builder::user_model::<AppUser>()` hace lo mismo para el código que construye el
`Builder` del servidor directamente, sin pasar por `Cli`.

---

## Varias réplicas

Parte del estado vive en un solo proceso. Detrás de un balanceador con dos o más
réplicas, cada pod guarda su propia copia:

- **Caché.** El valor por defecto `[cache] backend = "memory"` es un mapa por
  proceso. Use Redis o la caché en base de datos ([caché](caching.md)) para
  compartir contadores, bloqueos y marcas de un solo uso.
- **Límites de tasa, freno de inicio de sesión, bloqueo, nonces HMAC.**
  `RateLimitLayer`, los límites de inicio de sesión por IP y globales, el bloqueo
  por nombre de usuario y el almacén de nonces HMAC cuentan en la caché compartida
  de la app: `[cache] backend = "redis"` (la `Cli` la conecta en `runserver`) o
  `cache::configure_shared(cache)` al arrancar. Sin ella cuentan por proceso, así
  que el límite real es el límite por el número de réplicas, y el arranque registra
  un aviso que nombra cada uno. Un almacén con su propia caché la conserva.
  En el tier prod el bloqueo de cuentas debe ser compartido: `runserver` y
  `server::Builder::serve` no arrancan cuando cuenta por proceso o en una
  `NullCache`. Instala la caché antes de `run()`, no en un hook de arranque.
- **Bloqueos.** Un `DistributedLock` sobre la caché en memoria solo bloquea un
  proceso.
- **Caídas de la caché.** Ante un error de caché, estas comprobaciones dejan pasar
  la solicitud y lo registran. `.on_store_error(OnStoreError::Deny)` en
  `RateLimitLayer`, `CacheRateLimitLayer`, `LoginThrottle`, `HmacAuthLayer` o
  `IdempotencyLayer` la rechaza en su lugar: `429` desde un limitador, `503` en otro
  caso. Deny cambia disponibilidad por protección: quien pueda romper la caché
  bloquea entonces esas solicitudes.
- **Revocación de JWT.** Compartida por defecto: `auth_routes` y el router MCP
  guardan los tokens revocados en el registro. Un `InMemoryJtiStore` que instalas
  no avisa a otras réplicas, así que el tier prod lo rechaza en
  `auth_routes::JwtAuth` y como `impersonation_jti_store` del admin de tenant.
- **Correo y trabajos.** `Cli::mailer` (si no, `[mail] backend`) es un mailer por
  proceso, que reciben los handlers como `Extension<BoxedMailer>` y `Cli::jobs`; el
  tier prod rechaza uno `console` o `memory`. `Cli::jobs` (no con `Cli::tenancy`)
  construye la cola de la app sobre el pool que sirve después de que el arranque lo
  migre ([trabajos](jobs.md#un-trabajo-que-lee-la-base-de-datos)).
- **Overrides de i18n.** Cada proceso tiene su propia copia. Las otras réplicas
  ven un cambio después de llamar a `refresh_overrides` ([i18n](i18n.md)).
- **MCP.** El bus de notificaciones y el registro de cancelaciones viven en un
  solo proceso. Un frame `list_changed` o de progreso solo llega a los clientes
  SSE del mismo pod, y un `notifications/cancelled` que llega a otro pod se
  ignora ([MCP](mcp.md)).
- **Claves de sesión.** Fuera de prod, sin `RUSTANGO_SESSION_SECRET`, el
  servidor tenancy guarda sus claves de sesión de tenant y de operador en
  `./var/` en cada pod. Una sesión creada en un pod se rechaza entonces en otro.
  Defina `RUSTANGO_SESSION_SECRET` en cada nivel que ejecute más de un pod.
- **Archivos de marca.** La consola de operador guarda los logos en un directorio
  local por defecto ([consola de operador](operator-console.md)).

### Apagado

Con SIGTERM el servidor:

1. Deja de aceptar al instante. El listener se cierra, así que las conexiones
   nuevas a este pod se rechazan.
2. Pide a cada conexión abierta que se cierre tras su petición en curso.
3. Envía Close 1001 a cada WebSocket de `WsHub` y termina cada stream SSE
   envuelto en `Shutdown::cut`, como el stream de MCP ([WebSockets](websockets.md)).
4. Espera a las conexiones abiertas hasta `[server] shutdown_timeout_secs`
   (20 por defecto; `server::Builder::drain_timeout` en código), luego registra
   un aviso y cierra el resto.
5. Detiene el planificador, la cola de `Cli::jobs` y los workers de
   `Cli::tenant_jobs`, en ese orden, y luego ejecuta `Cli::on_shutdown`.

Kubernetes saca un pod que se detiene de su Service un poco después de enviar
SIGTERM, así que aún llegan algunas conexiones nuevas y se rechazan. Añada un
`sleep` corto en `preStop` para que el pod sirva hasta que lo retiren. Ponga
`terminationGracePeriodSeconds` por encima del sleep más `shutdown_timeout_secs`:

```yaml
spec:
  terminationGracePeriodSeconds: 30
  containers:
    - name: web
      lifecycle:
        preStop:
          sleep:
            seconds: 5 # Kubernetes 1.30+; antes: exec: { command: ["sleep", "5"] }
```

`/ready` hace ping a la base con `SELECT 1`. Cuando todas las conexiones del pool
están ocupadas dentro de los 30 segundos siguientes a un ping correcto, informa
la base como lista sin ping, para que un pico de tráfico no haga fallar todas las
réplicas a la vez. Pasados 30 segundos vuelve a hacer ping, así que una base
colgada sigue dando `503`. Cada proceso guarda su propio último ping.

Una respuesta de `/ready` se reutiliza 1 segundo, así que una avalancha de sondas
ejecuta las comprobaciones una vez por segundo; `HealthRouter::ready_cache(d)` lo
cambia. El servidor mantiene como máximo `RUSTANGO_MAX_CONNECTIONS` (10 000)
conexiones; la siguiente espera en la cola del kernel.

Ejecute `manage dbmigrate apply` una vez como Job previo al despliegue y arranque
la app con `[migrate] boot = "wait"`: `/ready` sigue en 503 hasta que el Job haya
aplicado todas las migraciones (vea `runserver` más arriba). Un Job que termina
con 75 reanuda al repetirlo.

---

## Subcomandos personalizados

Un crate puede añadir sus propios verbos, y la app también. Aparecen en
`--help` bajo el crate que los registró y se ejecutan como los integrados.

**Desde un crate** — `register_command!` registra el verbo al enlazar, así
la app anfitriona no cambia `main`:

```rust
use std::io::Write as _;
use rustango::manage::CommandContext;

// In any crate the binary links, e.g. a CMS library.
rustango::register_command!(
    "reset-link",
    "Print a password-reset link for a user",
    |mut ctx: CommandContext, args: Vec<String>| async move {
        let user = args.first().ok_or("usage: reset-link --tenant <slug> <user>")?;
        let pool = ctx.tenant_pool().ok_or("pass --tenant <slug>")?.clone();
        // ... look the user up on `pool` with the ORM ...
        writeln!(ctx.stdout(), "link for {user}")?;
        Ok(())
    },
);
```

**Desde la app** — el método de builder `Cli::command`:

```rust
rustango::manage::Cli::new()
    .tenancy()
    .command("import-csv", "Import a CSV file", |ctx, args| async move {
        my_csv_importer::run(ctx.pool(), &args).await?;
        Ok(())
    })
    .run()
    .await
```

El handler recibe un `CommandContext` y los argumentos tras el verbo:

- `ctx.pool()` — la base de datos de la app; en un proyecto multi-tenant, el registro.
- `ctx.tenant_pool()` / `ctx.tenant()` — con `Cli::tenancy()`,
  `--tenant <slug>` se quita de los argumentos y abre el pool de ese tenant
  (modo esquema o base de datos, cualquier backend). `ctx.tenant_by_slug(slug)`
  abre cualquier otro.
- `ctx.settings()` — la configuración pasada a `Cli::with_settings*`.
- `ctx.stdout()` — adónde va la salida.

```bash
cargo run -- reset-link --tenant acme alice
```

#### Leer los argumentos

`args` es una simple lista de palabras. `ArgSpec` la lee por ti. Dices qué
acepta el comando, como los campos de un formulario, y él los rellena:

```rust
use rustango::manage::{ArgSpec, Cli};

Cli::new().command("remind", "Mail a reminder", |_ctx, args| async move {
    let a = ArgSpec::new("remind <user> [--days <n>] [--tag <t>]... [--dry-run]")
        .positionals(1)
        .option("--days")
        .option("--tag")
        .switch("--dry-run")
        .parse(&args)?;

    let user = a.required(0)?;                                  // "alice"
    let days: u32 = a.value("--days")?.unwrap_or("7").parse()?; // 3
    let tags = a.values("--tag");                               // ["vip", "new"]
    if a.has("--dry-run") {
        println!("would remind {user} after {days} days, tags {tags:?}");
        return Ok(());
    }
    // ... send the mail ...
    Ok(())
})
```

```bash
cargo run -- remind alice --days 3 --tag vip --tag=new --dry-run
```

| Declaras | Lees | Significado |
|---|---|---|
| `.positionals(n)` | `required(i)`, `positional(i)` | Hasta `n` palabras que no son flags, contadas desde 0 |
| `.switch("--dry-run")` | `has("--dry-run")` | Un flag que está o no está |
| `.option("--days")` | `value("--days")`, `values("--tag")` | Un flag con valor: `--days 3` o `--days=3` |

Todo lo que no declaraste se rechaza, así que un error al teclear nunca ejecuta
el comando por accidente:

| Escribes | Respuesta |
|---|---|
| `remind alice --dry-rnu` | ``remind: unknown flag `--dry-rnu` `` y el uso |
| `remind alice bob` | ``remind does not take `bob` `` y el uso |
| `remind alice --days` | `--days requires a value` |
| `remind` | `usage: remind <user> …` (de `required(0)`) |
| `remind --help` | Muestra el uso, código de salida 0 |

`value` rechaza un flag dado dos veces; usa `values` si puede repetirse. Leer un
flag que nunca declaraste provoca un panic, así ves el error en la primera
ejecución.

#### Un comando, todos los tenants

`--all-tenants` ejecuta el comando para cada tenant activo, uno tras otro. Es
como un cartero con una carta para cada casa: tu handler se llama una vez por
tenant, y cada llamada encuentra su tenant en `ctx.tenant()` y
`ctx.tenant_pool()`. Escribes el handler una sola vez, sin bucle.

```bash
cargo run -- reset-link --tenant acme alice     # one tenant
cargo run -- reset-link --all-tenants alice     # every active tenant
```

Un tenant que falla no detiene a los demás. Al final el comando falla (código
de salida 1) y nombra cada tenant fallido con su motivo:

```text
reset-link failed for 1 of 3 tenant(s):
  globex: sweep failed: no user alice
```

| Escribes | Qué pasa |
|---|---|
| `--tenant acme` | Se ejecuta una vez, en `acme` |
| `--all-tenants` | Se ejecuta una vez por tenant activo; los inactivos quedan fuera |
| ninguno | Se ejecuta una vez; `ctx.tenant()` es `None` |
| los dos | Rechazado: `--tenant and --all-tenants: pick one` |

rustango no escribe ninguna línea por tenant, así tu salida queda limpia para
los scripts. Imprime tú el slug de `ctx.tenant()` cuando lo quieras. Los dos
flags necesitan `Cli::tenancy()`; sin él se quedan en los argumentos.

Un nombre que choca con un verbo integrado, o registrado dos veces, hace
que `Cli::run` falle al arrancar con ambos nombres en el error.

`Cli::run_with_args(args)` ejecuta la CLI con los argumentos que le pase (sin el
nombre del programa) en lugar de los del proceso, por ejemplo desde un test.

**Conexión a la base de datos.** Todos los verbos, el servidor y los
comandos propios leen la base de datos de `DATABASE_URL`, o de `DB_DRIVER`,
`DB_HOST`, `DB_PORT`, `DB_USER`, `DB_PASSWORD` (o `DB_PASSWORD_FILE`, un
archivo que la contiene), `DB_NAME` y `DB_PARAMS`. Para SQLite, ponga
`DB_DRIVER=sqlite` y la ruta del archivo en `DB_NAME`. Definir a la vez
`DB_PASSWORD` y `DB_PASSWORD_FILE` es un error. Si ambos estilos están
definidos, gana `DATABASE_URL`, un único aviso (con la contraseña oculta) lo
indica y `check --deploy` lo lista; así que use un solo estilo.

---

## Flujos de trabajo comunes

### Configuración inicial del proyecto (single-tenant)

```bash
cargo rustango new myapp
cd myapp
cp .env.example .env             # edit DATABASE_URL
docker compose up -d
cargo run -- dbmigrate apply     # engine v1 (MariaDB): makemigrations, then migrate
cargo run                        # serve at :8080
```

### Configuración inicial del proyecto (tenancy)

```bash
cargo rustango new myapp --template tenant
cd myapp
cp .env.example .env             # edit DATABASE_URL + RUSTANGO_APEX_DOMAIN
docker compose up -d
cargo run -- dbmigrate make                               # files for your models
cargo run -- dbmigrate apply                              # registry + every tenant
cargo run -- create-operator admin --password correct-horse-42
cargo run -- create-tenant acme --display-name "ACME Inc" \
                  --host-pattern acme.localhost
cargo run -- create-user acme alice --password Tenant-pw-2026 --superuser
cargo run                        # serve at :8080
```

### Añadir tenants después de que la app ya está en marcha

Una app de tenancy real normalmente acumula modelos y migraciones mucho antes de
que se registre su primer tenant. Este flujo funciona en cualquier punto de la
vida del proyecto:

```bash
# 1. (any time) develop user models — define structs with #[derive(Model)],
#    add `pub mod ...;` to src/lib.rs.
# 2. Generate scope-aware migrations. In a tenancy project this writes
#    up to TWO files: one for the registry, one for the tenants.
#    (Engine v1: `makemigrations`.)
cargo run -- dbmigrate make

# 3. Apply migrations: the registry chain once, then every tenant's,
#    inactive tenants too. (Engine v1: `migrate`, active tenants only.)
cargo run -- dbmigrate apply

# 4. Provision a NEW tenant whenever (could be days, weeks, many
#    migrations later). The tenancy code applies every accumulated
#    tenant-scoped migration to the new tenant's schema in one pass —
#    the new tenant arrives at the same schema state as existing ones.
cargo run -- create-tenant acme --display-name "ACME Inc" \
                  --host-pattern acme.localhost
cargo run -- create-user acme alice --password Tenant-pw-2026 --superuser
```

Por qué esto es seguro:
- `#[rustango(scope = "registry")]` en `Org`/`Operator` mantiene los cambios en
  las tablas compartidas fuera de las migraciones por tenant.
- Cada tenant ejecuta solo las migraciones de tenant; los archivos de registry
  se ejecutan una vez, en el registro.
- `create-tenant` ejecuta las migraciones de tenant contra el esquema o la base
  de datos del nuevo tenant, así que arranca completamente al día sin arreglos
  manuales.

### Añadir un modelo

```bash
cargo run -- startapp blog        # if not done yet
# Edit src/blog/models.rs — rename the starter `Blog` to `Post`
#   (table = "posts") and add its fields
# (startapp already added `pub mod blog;` to src/lib.rs)
cargo run -- dbmigrate make       # engine v1: makemigrations
cargo run -- dbmigrate apply      # engine v1: migrate
```

### Añadir una API JSON para ese modelo

```bash
cargo run -- make:viewset PostViewSet --model Post
# Edit src/post_view_set.rs — fill in field lists
# Add `pub mod post_view_set;` to src/lib.rs
# Mount it in src/main.rs, as the end of src/post_view_set.rs shows:
#   .nest_with("/api", |pool| myapp::post_view_set::PostViewSet::router("/posts", pool))
cargo run                        # GET /api/posts now works
```

### Añadir un backfill de datos

```bash
# Engine v1. On engine v2, write a `data_sql` op by hand (migrations-v2.md).
cargo run -- add-data-op \
    --sql "UPDATE posts SET slug = lower(title) WHERE slug IS NULL" \
    --reverse-sql "UPDATE posts SET slug = NULL" \
    --name backfill_post_slugs
cargo run -- migrate
```

### Auditoría previa al despliegue

```bash
cargo run --release -- check --deploy
```

### Revertir la última migración

```bash
cargo run -- dbmigrate down 1     # engine v1: downgrade 1
```

### Aplicar una migración de tenancy a un scope específico

```bash
# Engine v1. Engine v2's `dbmigrate apply` runs the registry, then every tenant.
cargo run -- migrate-registry            # registry-scoped only
cargo run -- migrate-tenants             # tenant-scoped, fan-out across orgs
```

### Dar de baja un tenant

```bash
cargo run -- drop-tenant acme            # soft (reversible)
cargo run -- purge-tenant acme           # hard (drops schema/db)
```

---

## Ajuste fino del pool de tenants

Los tenants en modo database obtienen su propio pool de conexiones (un conjunto
de conexiones de base de datos reutilizadas, en cualquier backend), cacheado por slug en
[`TenantPools`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/src/tenancy/pools.rs). Por defecto un pool se
construye **de forma perezosa, en el primer request del tenant**, a menos que
actives el pre-calentamiento. Los ajustes viven en `TenantPoolsConfig`:

| Campo | Por defecto | Propósito |
|---|---|---|
| `max_cached_database_pools` | 64 | Tope de la caché de pools. Una vez llena, se cierra el pool del tenant usado hace más tiempo. |
| `database_pool_max_connections` | 16 | `max_connections` por pool. Mantenlo pequeño para que un fan-out de tenants no agote el `max_connections` de PG. |
| `database_pool_min_connections` | 0 | Mantiene N conexiones calientes en todo momento. `≥1` reduce la latencia del primer request al pagar el round-trip de TCP/TLS/auth en el arranque. |
| `database_pool_acquire_timeout` | 30s | Cuánto espera `pool.acquire()` antes de dar error `PoolTimedOut`. |
| `database_pool_idle_timeout` | 10 min | Cierra las conexiones inactivas tras esta duración. Se defiende de los cortes por load-balancer / `idle_in_transaction_session_timeout`. |
| `database_pool_max_lifetime` | 30 min | Fuerza la rotación de conexiones para que las credenciales arrendadas por vault se refresquen. |
| `prewarm_active_tenants` | false | Cuando es true, `Server::Builder::serve` llama a `prewarm_database_tenants()` en el arranque. |
| `max_cached_scoped_pools` | 16 | Tope de pools por tenant en caché para los tenants en modo esquema. |
| `scoped_pool_max_connections` | 3 | `max_connections` del pool de consultas de un tenant en modo esquema (`t.pool()`). |
| `scoped_held_pool_max_connections` | 1 | `max_connections` del pool de conexiones retenidas de un tenant en modo esquema (`Tenant::conn`). Por encima, una petición espera hasta `database_pool_acquire_timeout` y luego recibe un 503 (`TenancyError::TenantConnBusy`). |
| `max_concurrent_pool_builds` | 16 | Pools en modo base construidos a la vez; una construcción espera hasta `database_pool_acquire_timeout`, luego 503. `0` = sin límite. |
| `max_pool_builds_per_minute` | 600 | Pools en modo base construidos por minuto; por encima 503. `0` = sin límite. |

Los tenants en modo esquema pueden abrir `max_cached_scoped_pools × (scoped_pool_max_connections + scoped_held_pool_max_connections)`
conexiones en el servidor del registro (64 por defecto), dimensionadas con el pool del registro
para un Postgres estándar (`max_connections = 100`); el arranque avisa si el servidor permite
menos tras sus plazas reservadas, incluso antes del primer tenant. Súbelos en un servidor mayor o detrás de PgBouncer.

Con `Cli`, pasa la configuración mediante `Cli::with_tenant_pools(config)`.

### Pre-calentar en el arranque

Dos formas de activarlo:

1. **Automática** — establece `prewarm_active_tenants = true` en el
   `TenantPoolsConfig` que le pasas a `TenantPools::new(...).config(...)`.
   `Server::Builder::serve` ejecuta el pre-calentamiento antes de hacer el bind.

2. **Verbo de CLI** — `cargo run -- prewarm-pools` construye pools para cada
   tenant activo en modo database y termina. Útil como hook posterior al
   despliegue (p. ej., tras una rotación de credenciales), o para validar que
   cada tenant es accesible antes de conmutar un load-balancer.

El pre-calentamiento recorre `Org::objects().where(active = true, storage_mode =
"database")` y hace corto-circuito cuando se alcanza el tope de la caché
(reportado como `skipped_cap` en el [`PrewarmReport`]). Los fallos de
construcción por tenant registran un `tracing::warn!` pero no abortan el bucle.

### Tracing

`tenant_pool_init` es un `tracing::info_span!` que envuelve la
construcción del pool en la ruta fría, y los eventos que contiene llevan
el target `rustango::tenancy::pools`. Suscríbete para ver la latencia de
construcción por tenant:

```text
INFO rustango::tenancy::pools: tenant pool connected (database mode)
     slug=acme elapsed_ms=42 min_conn=1 max_conn=4
```

Actívalo con `RUST_LOG=rustango::tenancy::pools=info`. Un filtro sobre
`crate::tenancy::pools` no casa nada — un target es una cadena, no una
ruta; ver [Logging](logging.md#targets-nombrar-el-subsistema).

### Trampa de configuración — TLDs `.local` de macOS

Si accedes al admin del tenant vía `http://acme.local:8080/admin/` en macOS y ves
una pausa de 5 segundos en cada request: eso es **Bonjour / mDNS**, no
**Rustango**. El resolver de macOS trata `.local` de forma especial y espera el
timeout completo de mDNS antes de recurrir a `/etc/hosts`. Dos soluciones:

1. **Usa un TLD diferente**: `127.0.0.1 acme.localhost` funciona sin retraso.
   `localhost` está reservado (RFC 6761) y omite mDNS.
2. **Ejecuta dnsmasq** con una zona `.local` que apunte a 127.0.0.1 para que el
   SO obtenga una respuesta inmediata.

Confírmalo con `curl -w "%{time_connect}\n"`: si `time_connect` muestra ~5s pero
cae a milisegundos con `--resolve acme.local:8080:127.0.0.1`, estás topándote con
mDNS.


---

## Véase también

- [Recetario del ORM](orm.md)
- [Scaffolding](scaffolding.md)
- [ViewSets](viewsets.md)
- [Serializers](serializers.md)
- [Guía de seguridad](security.md)
