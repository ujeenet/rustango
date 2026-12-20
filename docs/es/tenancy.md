# Multi-tenancy

Una app rustango puede servir a muchos clientes. Cada cliente es un
**tenant**: una fila `Org` en la base de datos **registry**. Cada petición se
asocia a su tenant, y los datos del tenant viven en su propio schema o en su
propia base de datos.

Esta página explica cómo encajan las piezas. Para los pasos, mira
[la consola de operador](operator-console.md), [la CLI `manage`](manage.md#comandos-de-tenancy)
y [bases de datos de tenant en un servidor guardado](tenant-databases.md).

[![Una petición pasa por la cadena de resolvers (host, hosts extra, prefijo de ruta, cabecera opcional) hasta una fila Org en el registry; la Org elige el pool del tenant, que llega a un schema de Postgres o a la base de datos propia del tenant](../img/tenancy.png)](../img/tenancy.png)

## Tabla de contenidos

- [Registry y tenant](#registry-y-tenant)
- [Cómo una petición encuentra su tenant](#cómo-una-petición-encuentra-su-tenant)
- [Dos formas de llegar a un tenant](#dos-formas-de-llegar-a-un-tenant)
- [Modos de almacenamiento](#modos-de-almacenamiento)
- [Pools](#pools)
- [Migraciones](#migraciones)
- [Credenciales y cachés se atan al id de la org](#credenciales-y-cachés-se-atan-al-id-de-la-org)
- [Ciclo de vida](#ciclo-de-vida)

## Registry y tenant

El **registry** es la única base de datos que la app conoce al arrancar
(`DATABASE_URL`). Guarda lo que comparte todo el despliegue:

- `rustango_orgs`: una fila por tenant, con su slug, modo de almacenamiento,
  URL de base de datos, host, prefijo de ruta, puerto y estado activo;
- `rustango_org_hosts`: hostnames extra de un tenant;
- `rustango_operators`: las personas que operan el despliegue;
- `rustango_db_servers` y `rustango_tenant_databases`: servidores guardados
  y las bases de datos que rustango creó en ellos;
- `rustango_provisioning_runs` y sus eventos, proveedores SSO compartidos,
  dispositivos TOTP de los operadores.

Todo lo demás vive **por tenant**: `rustango_users`, roles y permisos,
`rustango_api_keys`, el registro de auditoría y tus propios modelos.

Un modelo dice dónde vive con `scope`. `tenant` es el valor por defecto, así
que solo escribes `scope = "registry"` para tablas compartidas:

```rust
use rustango::sql::Auto;
use rustango::Model;

// Una tabla compartida, en el registry.
#[derive(Model)]
#[rustango(table = "billing_plans", scope = "registry")]
pub struct BillingPlan {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub name: String,
}

// Sin scope: `tenant` es el valor por defecto. Cada tenant tiene su tabla.
#[derive(Model)]
#[rustango(table = "invoices")]
pub struct Invoice {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub total_cents: i64,
}
```

Operadores y usuarios de tenant nunca se mezclan. Los operadores viven en el
registry y entran por el dominio apex. Los usuarios de tenant viven en su
tenant y nunca ven la consola.

[![Tablas del registry con scope registry, migradas por migrate-registry; tablas de tenant (usuarios, roles, claves API, auditoría, tus modelos) con scope tenant, migradas por migrate-tenants; migrate ejecuta las dos en orden](../img/tenancy-registry.png)](../img/tenancy-registry.png)

## Cómo una petición encuentra su tenant

Un **resolver** convierte una petición en una `Org`. El servidor prueba una
cadena de resolvers en orden, y gana el primero que coincide:

1. **Host.** La cabecera `Host` es igual al `host_pattern` del tenant, por
   ejemplo `acme.app.com`. La comparación es exacta. Si no das un host,
   `create-tenant` pone `<slug>.<apex>`, pero solo sin `--path-prefix` y con
   el apex configurado.
2. **Hosts extra.** Un hostname atado al tenant en `rustango_org_hosts`.
   Nunca gana al host propio de otro tenant.
3. **Prefijo de ruta, solo en el apex.** `app.com/acme/...` coincide con el
   tenant cuyo `path_prefix` es `/acme`. En cualquier otro host la ruta no
   elige tenant.
4. **Cabecera (opcional).** `Builder::header_resolver` añade una cabecera al
   estilo `X-Org` después de las demás. Úsala con
   `HeaderResolver::allow_only`: el cliente elige el valor de la cabecera. En
   el nivel prod el servidor no arranca sin él
   (`TenancyError::OpenHeaderResolver`), y `ChainResolver::push` y `TenantAdminBuilder::build` entran en pánico, salvo que llames a
   `.allow_any_tenant("motivo")` porque cada credencial está ligada a un tenant.

Solo coinciden los tenants **activos**. El apex solo (`RUSTANGO_APEX_DOMAIN`)
no resuelve a ningún tenant: sirve la consola de operador. El apex más un
prefijo de ruta sí resuelve, y también una petición al apex con la cabecera
`X-Org` cuando `HeaderResolver` está activo. Una petición sin
tenant recibe un 404 de las rutas de tenant, o va a
[`unresolved_tenant`](operator-console.md#hosts-desconocidos) si lo
configuras.

**Puerto.** El servidor incluido (`Builder::serve`, `run-server`) no
enruta por puerto, y no hay forma de añadir `PortResolver` a su cadena. Un
tenant que solo se alcanza por su puerto no se alcanza ahí. `PortResolver`
(lee el puerto del listener, nunca la URI del cliente) solo funciona en una
cadena que construyes y sirves tú.

Un tenant sin host, sin prefijo de ruta y sin puerto es **inalcanzable**, y
se rechaza: en `create-tenant`, en la consola y en una edición que cambie el
enrutado.

Los resultados se cachean 30 segundos. Otro servidor ve un tenant añadido,
borrado, suspendido o reactivado dentro de dos consultas de huella
(`RUSTANGO_HOST_GEN_CHECK_SECS`, 5 segundos por defecto). Un cambio en
`host_pattern`, `database_url` o `schema_name` no mueve la huella; se ve
tras la caché de 30 segundos.

En un handler, usa `TenantScope` (no retiene conexión) o `Tenant` (retiene
una conexión durante la petición):

```rust
use axum::http::StatusCode;
use rustango::tenancy::extractors::TenantScope;
use rustango::sql::CounterPool as _;

async fn invoice_count(t: TenantScope) -> Result<String, StatusCode> {
    // `t.org` es la Org encontrada. `t.pool()` es su pool.
    let n = Invoice::objects()
        .count(t.pool())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(format!("{}: {n} invoices", t.org.slug))
}
```

## Dos formas de llegar a un tenant

| Forma | Ejemplo | `Path` de la cookie |
|---|---|---|
| El host propio del tenant | `acme.app.com/admin` | `/` |
| El apex más su prefijo de ruta | `app.com/acme/admin` | `/acme` |

En su propio host el tenant tiene el host para él, así que las cookies usan
`Path=/`. Los navegadores separan las cookies por host.

Bajo un prefijo de ruta muchos tenants comparten el host apex. Por eso las
cookies del tenant usan `Path=/<prefix>`, y las cookies de `/acme` no se
envían a `/acmecorp`. Los enlaces y redirecciones del admin del tenant
llevan el prefijo también.

El enrutado por host es la opción más fuerte en producción. Los prefijos de
ruta son útiles en desarrollo, donde tienes un solo host.

Los tenants con prefijo de ruta comparten además el origen del apex con la
consola de operador. Un script en una página del tenant corre entonces en el
origen de la consola y puede actuar allí como un operador con sesión, o en el
admin de otro tenant con prefijo. El servidor avisa al arrancar cuando sirve
ambos. En producción, da a cada tenant su propio host, o no abras páginas de
tenants en el navegador que usas para la consola.

## Modos de almacenamiento

Cada tenant tiene un `storage_mode`: `schema` o `database`. En Rust,
`Org.storage_mode` es un `StorageMode` y `Org.backend_kind` un `BackendKind`,
ambos guardados como texto (ver [campos enum](models.md#campos-enum-guardados-como-texto)).

[![Modo schema: una base de datos Postgres con un schema por tenant, el search_path es el schema del tenant más schemas que solo tienen extensiones, y el pool rechaza un schema que falta, un schema con nombre de rol o un public con una tabla de tenant que falta en el schema. Modo database: cada tenant tiene su propia base de datos en el mismo backend que el registry](../img/tenancy-storage-modes.png)](../img/tenancy-storage-modes.png)

### Modo schema (solo Postgres)

Todos los tenants comparten la base de datos Postgres del registry. Cada
tenant tiene su schema, con el nombre del slug salvo que pongas
`schema_name`. El `search_path` de una conexión de tenant es:

1. el schema del tenant;
2. después cada schema que solo tiene extensiones, para que los tipos y
   funciones de las extensiones sigan funcionando.

`public` está en la ruta solo cuando una extensión vive allí. Cualquier otro
schema entra solo cuando no tiene más que objetos de extensiones y ninguna
org lo nombra, así que los schemas de otros tenants nunca aparecen en la
ruta.

Con el engine v1, `public` con una extensión sigue en la ruta del tenant (las
migraciones siempre lo añaden), así que una tabla que falta en el schema del tenant se lee de
`public`. El engine v2 deja `public` fuera salvo que solo tenga objetos de
extensiones, y una tabla que falta da error.

Un pool de tenant **no se abre** cuando:

- falta el schema (ejecuta `migrate-tenants` para él);
- el schema tiene el nombre de un rol de la base de datos, cuyas sesiones lo
  verían primero;
- un schema de extensiones en la ruta, como `public`, tiene una tabla de
  tenant que falta en el schema del tenant. Las consultas leerían esa tabla;
- un nombre de schema en la ruta contiene un tabulador o un salto de línea.
  Renombra el schema.

**Cada tenant en modo esquema inicia sesión con su propio rol.** Los pools de tenants se conectan como un rol (`rgo_t_<hash>`) que puede usar el esquema del tenant y, con
[`[tenancy.schema_aliases]`](schema-aliases.md#nombres-por-tenant-tenancyschema_aliases),
sus propios esquemas hermanos (los compartidos, solo lectura), y nada más. El SQL de un tenant que nombra el esquema de otro tenant o una tabla del registry recibe
`permission denied`, incluso tras un `SET ROLE` o `set_config('role', …)`.
Las migraciones, el aprovisionamiento, los verbos manage y la consola de operador mantienen el login del registry. Un pool de tenant lee y escribe filas, pero no crea nada: ni tabla, ni trigger, ni función, ni objeto temporal. Para DDL en tiempo de ejecución, como una tabla de jobs, usa `pools.ddl_pool(&org)`: el login del registry sobre el esquema del tenant.

- El login del registry necesita `CREATEROLE`
  (`ALTER ROLE <login> CREATEROLE`); la CLI y el servidor se niegan a arrancar sin él en cuanto existe un tenant en modo esquema.
- Las contraseñas de los roles son un HMAC bajo `RUSTANGO_TENANT_ROLE_SECRET` (base64,
  32+ bytes: `openssl rand -base64 32`). Defínelo en el nivel prod, igual en cada proceso; dev guarda una clave en `./var/.rustango_tenant_role.key`.
  El servidor solo recibe un verificador SCRAM, nunca la contraseña.
- El aprovisionamiento crea el rol y sus permisos, y las migraciones refrescan los permisos. Un tenant anterior a 0.66.0 recibe su rol en su primer login;
  `cargo run -- ensure-tenant-roles` lo hace para todos a la vez.
  Purgar un tenant borra su rol.
- El login del registry recibe TEMP sobre la base y CREATE sobre cada esquema desde PUBLIC, donde puede. Donde no puede (en Postgres 14 y anteriores `public` pertenece al superusuario de arranque), el arranque se niega y nombra el `REVOKE` que debe ejecutar el propietario. Otros roles que necesiten tablas temporales necesitan su propio `GRANT TEMPORARY`.
- Para rotar el secreto, pon el valor nuevo en `RUSTANGO_TENANT_ROLE_SECRET`
  y el antiguo en `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` en cada proceso.
  Los pools inician sesión con el que tenga el rol. Luego ejecuta `ensure-tenant-roles` y, cuando termine, borra el valor antiguo. Un pool nunca restablece una contraseña por sí mismo, así que dos procesos con secretos distintos no se deshacen el trabajo.
  Los tenants en modo base de datos también tienen logins propios en
  PostgreSQL y MySQL; los tenants SQLite no tienen, solo un archivo. Ver
  [el login propio de un tenant](tenant-databases.md#5-el-login-propio-de-un-tenant).
- `pg_hba.conf` debe dejar que estos roles inicien sesión como el login del registry. Detrás de PgBouncer, dale una `auth_query` para que pueda autenticarlos. PgBouncer mantiene un pool de servidor por usuario, así que cada tenant activo tiene el suyo: presupuesta `max_db_connections` (o un `pool_size` por usuario), no `default_pool_size` por el número de tenants.
- `max_cached_scoped_pools = 0` se rechaza al arrancar: cada petición abriría un login nuevo.
- `TenantPoolsConfig::default().with_schema_tenant_roles(false)` lo desactiva y comparte el login del registry, como antes de 0.66.0.

Una extensión en el propio schema del tenant no es problema: ese schema va
primero en la ruta. Una extensión en el schema de otro tenant, o en un
schema con objetos propios, queda fuera de la ruta, con un aviso. Muévela con
`ALTER EXTENSION <name> SET SCHEMA public`.

En MySQL y SQLite el modo schema se rechaza con un mensaje que apunta al
modo database.

### Modo database (Postgres, MySQL, SQLite)

Cada tenant tiene su propia base de datos. `database_url` guarda la
conexión: una URL literal, una referencia `env://VAR` o un valor sellado
`enc:v1:`. Hay dos formas de tenerla:

- traer la URL de una base de datos existente;
- dejar que rustango cree la base de datos y un login propio en un servidor
  guardado. Mira
  [bases de datos de tenant en un servidor guardado](tenant-databases.md).

Un tenant usa el backend del registry.

### Cuál elegir

| | Modo schema | Modo database |
|---|---|---|
| Backends | Postgres | Postgres, MySQL, SQLite |
| Aislamiento | schemas en una base de datos, un login | una base de datos cada uno, y su propio login en un servidor guardado |
| Conexiones | al servidor del registry | por base de datos de tenant |
| Copia y restauración | toda la base de datos | por tenant |
| Bueno para | muchos tenants pequeños | menos tenants, más grandes o regulados |

Eliges por tenant, así que un despliegue puede tener los dos.

```bash
cargo run -- create-tenant acme                                  # modo schema, en un registry Postgres
cargo run -- create-tenant globex --server main                  # modo database, creado en un servidor guardado
cargo run -- create-tenant initech --mode database --database-url "postgres://..."
```

## Pools

`TenantPools` entrega un pool por tenant. Lo que hace:

- **Se construye al primer uso.** La primera petición de un tenant resuelve
  su URL y conecta. Muchas peticiones a un tenant frío comparten una sola
  construcción.
- **En caché y con límite.** Hasta 64 pools de modo database y 16 tenants de modo
  schema, contados por separado. Pasado el límite se expulsa el tenant usado
  hace más tiempo, que reconecta en su siguiente petición.
- **Dos por tenant en Postgres.** Uno para consultas (`t.pool()`) y otro
  para la conexión que retiene un extractor `Tenant`, para que una conexión
  retenida nunca espere a las consultas.
- **Se reconstruye al cambiar.** Un pool recuerda la URL o el schema con que
  se creó. Cuando la `Org` nombra otro, la siguiente petición crea un pool
  nuevo.
- **Etiquetado.** Una conexión Postgres en modo database lleva
  `application_name=rustango-tenant:<org id>`, para que una purga pueda
  terminar sus sesiones. Los pools de modo schema no se etiquetan.

Por defecto: 16 conexiones por pool de modo database; por tenant de modo
schema 3 en el pool de consultas y 1 en el pool retenido, 16 tenants en caché;
ninguna conexión inactiva mantenida, timeout de inactividad
10 minutos, vida máxima 30 minutos, timeout de acquire 30 segundos.

Las conexiones se multiplican por tenant y por proceso. Ajústalas con
`Builder::tenant_pools`:

```rust
use rustango::tenancy::{TenantDb, TenantPoolsConfig};

fn sized<DB: TenantDb>(b: rustango::server::Builder<DB>) -> rustango::server::Builder<DB> {
    b.tenant_pools(TenantPoolsConfig::default()
        .with_max_cached_database_pools(200)
        .with_database_pool_max_connections(4))
}
```

Para abrir de antemano el pool de cada tenant activo en modo database,
ejecuta [`prewarm-pools`](manage.md#prewarm-pools), usa el botón de la
consola o pon `.with_prewarm_active_tenants(true)`.

Las construcciones de pool en frío están limitadas: como máximo 16 a la vez
(`max_concurrent_pool_builds`) y 600 por minuto (`max_pool_builds_per_minute`);
por encima una petición recibe un 503 con `Retry-After`. `0` quita un límite.

El código de tenancy genérico recibe `DB: TenantDb`, un trait sellado para Postgres,
MySQL y SQLite (como hace `sized` arriba). `DB::into_pool(p)` convierte un
`rustango::sql::DbPool<DB>` en un `rustango::sql::Pool`. `pools.scoped_pool(&org)` devuelve
el pool de un tenant, `pools.acquire(&org)` retiene una de sus conexiones y
`pools.ddl_pool(&org)` puede cambiar sus tablas; los tres rechazan un tenant en
mantenimiento. Un tenant de modo database sin `database_url` abre la URL de
`TenantPools::url_template`, con `{slug}` cambiado por su slug. `TenantPools::<DB>::with_registry(pool)`
toma un registro en otro backend que los tenants, como tenants SQLite listados en Postgres.
Un pool de tenant abre un archivo SQLite y nunca lo crea, ni con `mode=rwc` en la
URL o la plantilla: lo crean el aprovisionamiento y las migraciones del tenant. Un
archivo que falta (como el de un tenant purgado) falla con
`TenancyError::DatabaseMissing`.

Un tenant con base propia cuyo `backend_kind` no es el backend de los pools se rechaza con `TenancyError::BackendMismatch`; corrige la fila con `repair-tenant --backend` o enruta el tenant a un servidor que coincida. Un pool que no puede conectar falla con `PoolError::Connect`, que lleva un `ConnectDiagnosis`: dice qué cambiar y nunca muestra la contraseña. Un archivo SQLite de tenant que sigue ocupado o bloqueado pasado el tiempo de adquisición recibe ese diagnóstico.

### Pools de tenants en una tarea en segundo plano

Una petición conoce su tenant. Un bucle que arrancas tú no lo conoce: no tiene
petición, así que nadie le da un pool. `Cli::tenant_tasks` le da a tu código un
`TenantPoolsHandle`. Piensa en el llavero del conserje: un solo llavero abre
todos los pisos.

```rust
use std::time::Duration;
use rustango::manage::Cli;
use rustango::tenancy::TenantPoolsHandle;

async fn count_invoices_every_hour(pools: TenantPoolsHandle) {
    let mut tick = tokio::time::interval(Duration::from_secs(3600));
    loop {
        tick.tick().await;
        let sweep = pools
            .for_each_tenant(|org, pool| async move {
                let n = Invoice::objects().count(&pool).await?;
                println!("{}: {n} invoices", org.slug);
                Ok::<_, rustango::sql::ExecError>(())
            })
            .await;
        match sweep {
            Ok(s) => println!("{} done, {} failed", s.succeeded(), s.failed()),
            Err(e) => eprintln!("could not list the tenants: {e}"),
        }
    }
}

fn with_tasks(cli: Cli) -> Cli {
    cli.tenancy().tenant_tasks(|pools| async move {
        tokio::spawn(count_invoices_every_hour(pools)); // start it, do not wait for it
        Ok(())
    })
}
```

El handle apunta a los pools que usa el propio servidor. Tu tarea no abre un
segundo grupo de conexiones, y los límites de arriba también la cuentan.
Clonarlo es barato.

| Llamada | Qué obtienes |
|---|---|
| `pools.for_each_tenant(f)` | Ejecuta `f` para cada tenant activo, uno a uno; un fallo no detiene a los demás. Lee el informe que devuelve |
| `pools.with_tenant(&org, f)` | Ejecuta `f` en el pool de un tenant |
| `pools.active_tenants()` | Las filas `Org` de los tenants activos |
| `pools.typed::<DB>()` | El `TenantPools<DB>` que hay detrás, para llamadas que lo piden, como `TenantJobs::for_org` |

Conviene saber:

- Tu función se ejecuta después de las migraciones y antes de que el servidor
  responda. Arranca el trabajo con `tokio::spawn` y vuelve. Un `Err` detiene el
  arranque.
- Se ejecuta en cada proceso `run-server` **y** en cada `run-workers`. Si solo
  uno puede hacer el trabajo, protégelo con un bloqueo ([jobs](jobs.md)).
- `for_each_tenant` te da los pools de los tenants. No escribas en el registro
  desde una tarea.
- Sin `Cli::tenancy()` el servidor se niega a arrancar y lo dice.
- En un comando propio, `ctx.tenant_pools()` devuelve el mismo tipo de handle.
  Si construyes el servidor tú mismo, usa
  `TenantPoolsHandle::new(builder.pools().clone())` tras el último setter del
  builder: un `tenant_pools(..)` posterior crea pools nuevos.

## Migraciones

Cada archivo de migración apunta al registro o a los tenants. En un proyecto con tenancy, `dbmigrate make` escribe
los dos tipos en archivos separados. Mira [el motor v2](migrations-v2.md).

| Comando | Qué ejecuta |
|---|---|
| `dbmigrate apply` | la cadena del registro, luego la de cada tenant, también los inactivos (`--active-only` los deja fuera) |
| `dbmigrate down` | necesita `--registry`, `--tenant <slug>` o `--all-tenants`; los tenants se revierten antes que el registro |
| `dbmigrate status` / `dbmigrate check --drift` | el registro, luego cada tenant |

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
```

Un proyecto del motor v1 (MariaDB, o aún sin pasar) usa estos en su lugar; allí `makemigrations --scope` elige un
tipo. Mira [migraciones](migrations.md).

| Comando | Qué ejecuta |
|---|---|
| `migrate` | migraciones del registry, luego migraciones de tenant en cada tenant activo |
| [`migrate-registry`](manage.md#migrate-registry) | migraciones del registry, solo en el registry |
| [`migrate-tenants`](manage.md#migrate-tenants) | migraciones de tenant, en cada tenant activo |

Cada tenant tiene su propio registro de migraciones, en su schema o su base
de datos. Un tenant que falla no detiene a los demás; el comando informa de
cada tenant al final. En modo schema se añade `public` al final de la ruta
mientras el tenant migra, y las comprobaciones estrictas de la ruta se
ejecutan después. Con `[tenancy.schema_aliases]`, cada
`TenantMigrationOutcome::databases` nombra lo que escribe la migración de
ese tenant: su propia base de datos (schema) y después sus hermanas por
tenant; las hermanas compartidas son de solo lectura y no aparecen.

Un servidor con tenancy del motor v2 migra el registro y cada tenant al
arrancar (`[server] migrate_on_boot = false` lo desactiva). Uno del motor v1
nunca migra al arrancar: ejecuta `migrate` como paso del despliegue. La
consola puede migrar un tenant; `migrate-tenants` no acepta slug.

### Ejecutar la flota desde código

`rustango::tenancy::migrate_tenants(&pools, dir, MigrateOptions::new())` es el único punto de entrada de la flota. Migra el registry, luego cada tenant, con el motor que usa el proyecto en `dir` (la ejecución de flota del motor v2, o los pases de registry y tenants del motor v1). Las variantes `migrate_tenants_*` están ocultas; usa esta.

- Devuelve un `TenantMigrationReport`: `registry` lista las migraciones del registry aplicadas, y `tenants` tiene un `TenantMigrationOutcome` por tenant (`slug`, `applied`, `error`, `databases`).
- Un tenant que falla se informa en el `error` de su resultado, no se devuelve; los demás siguen.
- Devuelve `Err` para la cadena del registry, para un rechazo antes de escribir nada (motor v2: un bloqueador, u otro plan de flota sin terminar), para un registry cuyo nombre coincide con el patrón de `[tenancy.schema_aliases]`, y cuando no se pueden leer las orgs.
- `MigrateOptions::new().registry_url(url)` da la URL del registry. Solo la necesitan los tenants en modo esquema: sus pools de migración inician sesión como el registry.
- `MigrateOptions::new().observer(&obs)` toma una `Fn(TenantMigrationEvent)` o un `TenantMigrationObserver`. El motor v1 emite cada evento; el motor v2 informa el plan y el resultado de cada tenant al terminar la ejecución de flota. El observador no debe bloquear.

### Hacer algo después de migrar un tenant

Un tenant nuevo suele necesitar unas filas para empezar: un plan gratis, un rol
por defecto, una página de bienvenida. `Cli::on_tenant_migrated` ejecuta tu función
en un tenant cuando sus migraciones ya están aplicadas. Primero las paredes,
después los muebles.

```rust
use rustango::manage::Cli;
use rustango::tenancy::TenantMigrated;

type HookError = Box<dyn std::error::Error + Send + Sync>;

/// Every tenant starts with one free plan.
async fn add_free_plan(tenant: TenantMigrated) -> Result<(), HookError> {
    let free = Plan::objects().filter("name", "free".to_owned());
    if free.count(tenant.pool()).await? > 0 {
        return Ok(()); // an earlier run added it
    }
    let mut plan = Plan { id: Auto::default(), name: "free".into() };
    plan.insert(tenant.pool()).await?;
    println!("{}: free plan added", tenant.org().slug);
    Ok(())
}

fn with_hook(cli: Cli) -> Cli {
    cli.tenancy().on_tenant_migrated(add_free_plan)
}
```

`tenant.pool()` es el pool propio del tenant, `tenant.org()` su fila en el registro
y `tenant.applied()` los nombres de las migraciones que aplicó esta ejecución.

Funciona con tenants de esquema y de base de datos, en los motores v1 y v2.

| Qué pasa | ¿Se ejecuta el hook? |
|---|---|
| Se crea un tenant (comando, consola, webhook) | Sí, antes de que el tenant esté activo |
| `dbmigrate apply`, `migrate`, `migrate-tenants`, la ejecución al arrancar | Sí, para cada tenant |
| El mismo comando otra vez, sin nada que migrar | **Sí, otra vez.** `applied()` está vacío |
| Una ejecución después de que el hook fallara | Sí, otra vez |
| Fallaron las migraciones del tenant | No |
| `dbmigrate apply --phase expand` | No, lo hace la siguiente ejecución completa |
| Una vuelta atrás (`down`, `downgrade`) | No |

Escríbelo de modo que una segunda ejecución no cambie nada: primero mira, luego
añade, como arriba. No te saltes el trabajo cuando `applied()` está vacío. Después
de un hook fallido también está vacío.

**Cuando falla.** Un error o un panic cuenta como fallo de ese tenant. El comando
nombra el tenant y termina con error, y los demás siguen. Las migraciones del
tenant quedan aplicadas. En el motor v2 el tenant responde 503 hasta que una
ejecución posterior tenga éxito, como tras una migración fallida; un tenant nuevo
queda inactivo.

```text
tenant `acme`: 3 migration(s) were applied, but the on_tenant_migrated hook failed: no plan table
```

En el código el error es `TenancyError::MigratedHook`.

Conviene saber:

- Que sea corto. La migración lo espera, un tenant tras otro (o `--parallel` a la
  vez). Para trabajo largo, encola un job.
- No inicies una migración dentro: la ejecución tiene el bloqueo y se esperaría a
  sí misma.
- Con un hook, cada ejecución del motor v2 abre todos los tenants, también los que
  no tienen nada que migrar.
- Llámalo varias veces para añadir más hooks; se ejecutan en ese orden y el primer
  fallo detiene los demás para ese tenant.
- Sin `Cli`, usa `Builder::on_tenant_migrated` o `TenantPools::on_tenant_migrated`.
- Una app con una sola base de datos tiene `Cli::seed` para esto;
  `on_tenant_migrated` sin `Cli::tenancy()` se rechaza.

### Bases de datos hermanas por tenant

Un modelo con `#[rustango(schema = "data_warehouse")]` puede vivir en una base de
datos junto a la de cada tenant, nombrada por tenant mediante
`[tenancy.schema_aliases]`:

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>app_[0-9a-f]{12})_web$'
no_tenant = "error"                       # o "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"           # por tenant: usa cada captura
reference = "shared_reference"           # compartido: sin captura
```

La base de datos de tenant `app_0123456789ab_web` lee `app_0123456789ab_dw`.
Las claves están en [alias de esquema](schema-aliases.md#nombres-por-tenant-tenancyschema_aliases).
Toda consulta por un pool, transacción o conexión de tenant usa los nombres de
ese tenant; también `with_tenant`, `for_each_tenant`, los jobs y el scheduler, y
los handlers a los que el extractor `Tenant` da una conexión desnuda (el
servidor abre un slot por petición para ellos). El registry recibe los nombres
`no_tenant`. MySQL usa bases hermanas, Postgres esquemas; SQLite no está
soportado.

- **Las hermanas por tenant** (una plantilla con captura) contienen modelos
  gestionados o no. Las migraciones las crean con sus tablas (ver
  [migraciones](migrations.md) y
  [motor v2](migrations-v2.md#tablas-en-otra-base-de-datos)); una purga las
  borra (ver [bases de tenant](tenant-databases.md)).
- **Las hermanas compartidas** (un nombre sin captura) son una sola base de
  datos para todos los tenants, así que cada tenant ve las mismas filas. Solo
  contienen modelos no gestionados (`managed = false`): nada las migra, crea o
  borra, y el motor v2 rechaza una FK hacia ellas.
- **Reclamaciones.** La tabla del registry `rustango_tenant_siblings` registra qué
  tenant posee cada nombre (también su propia base) en cada servidor, un dueño por
  nombre mediante un índice único; en MySQL, un dueño por nombre sea cual sea la escritura del servidor (`localhost`, `127.0.0.1`). La purga, los permisos y la comprobación de la
  regla se guían por esas reclamaciones, nunca por lo que la regla da hoy. Un tenant nuevo cuyo nombre propio rinde la regla de otro tenant se rechaza, aun antes de que ese lo reclame. Las
  reclamaciones de un tenant las hace su primera ejecución de migración, o la
  primera ejecución de flota para todos. Los nombres de hermanas son minúsculas,
  dígitos y `_`.
- **Permisos en Postgres.** El rol de un tenant recibe `USAGE` en cada uno de sus
  esquemas hermanos por tenant, permisos de filas (`SELECT`, `INSERT`, `UPDATE`,
  `DELETE`) sobre sus tablas y las secuencias, y privilegios por defecto para las
  tablas creadas después. Un esquema compartido recibe solo `USAGE` y `SELECT`.
  Las migraciones los refrescan con los demás permisos del rol. Los permisos de
  MySQL están en [bases de tenant](tenant-databases.md#notas-sobre-mysql).
- **Cambiar la regla** para tenants existentes no está soportado: el operador no
  debe hacerlo. La comprobación de reclamaciones rechaza una ejecución cuyos
  nombres difieren de los reclamados. No hay ningún comando para aceptar nombres
  nuevos.

## Credenciales y cachés se atan al id de la org

Un slug puede volver. Purga `acme` y crea un `acme` nuevo: tiene una fila
nueva, así que un `id` nuevo. rustango ata el estado del tenant a un
`TenantSlug`, que es el id de la org **más** el slug. Así el nuevo `acme` no
recibe nada del estado del anterior.

[![TenantSlug tiene el id de la org y el slug, espacio de nombres #org:7:acme; ata la cookie de sesión del tenant, el token de traspaso de suplantación, los claims JWT, las claves HMAC y de agentes MCP, las cachés con ámbito y de página, las claves de idempotencia, los locks y los enlaces de restablecimiento; tras una purga un acme nuevo tiene el id 8, así que la cookie y el JWT antiguos se rechazan y las entradas antiguas de caché nunca coinciden](../img/tenancy-identity.png)](../img/tenancy-identity.png)

Lo que lo lleva:

- la cookie de sesión del tenant y el token de traspaso de suplantación;
- los JWT: los claims `tenant` y `org_id` deben coincidir los dos;
- las claves de firma HMAC y las claves de agentes MCP atadas a un tenant;
- `CacheScope::for_tenant`, la caché de página, las claves de idempotencia
  y `CacheScope::locks`, todos con la clave `#org:<id>:<slug>`;
- los enlaces de restablecer contraseña y de verificación.

Las claves API y los usuarios del tenant viven en su propio almacenamiento,
que una purga borra. Una `Org` sin id (no leída del registry) no tiene
`TenantSlug`, y la autenticación la rechaza.

```rust
use rustango::cache::{BoxedCache, CacheScope};
use rustango::tenancy::extractors::TenantScope;
use rustango::core::tenant::TenantSlug;

fn tenant_cache(cache: BoxedCache, t: &TenantScope) -> Option<BoxedCache> {
    // `None` solo para una Org que no se leyó del registry.
    let tenant = TenantSlug::of(&t.org)?;
    Some(CacheScope::for_tenant(cache, &tenant).app())
}
```

Más en [caché con multi-tenancy](caching.md#caché-con-multi-tenancy).

## Ciclo de vida

| Paso | Consola | CLI |
|---|---|---|
| Crear | **Organizations → New tenant** | `create-tenant <slug>` |
| Editar enrutado, URL, marca | **Organizations → Edit** | `edit-tenant <slug>` |
| Suspender (conserva los datos) | **Deactivate** en la página del tenant | `drop-tenant <slug>` o `edit-tenant <slug> --deactivate` |
| Reactivar | la página de edición del tenant | `edit-tenant <slug> --activate` |
| Purgar (sin vuelta atrás) | **Purge** | `purge-tenant <slug>`, más `--purge-database` en modo database |

Un tenant suspendido no se resuelve, así que sus hosts no tienen tenant. Su
slug sigue ocupado hasta una purga. Una purga borra el schema o la base de
datos, y después la fila `Org`. En un servidor guardado también borra el
login del tenant; mira [purgar un tenant](tenant-databases.md#6-purgar-un-tenant).

Detalles: [la consola de operador](operator-console.md) y
[comandos de tenancy](manage.md#comandos-de-tenancy).

### Una fila que no se puede leer

Si el `storage_mode` o el `backend_kind` guardado de un tenant no es un valor que
esta versión conozca (una errata escrita a mano, por ejemplo `Schema`), ese tenant
falla al resolverse con un error claro. Los demás tenants siguen funcionando, y una
fila mala nunca abre el cortacircuitos del registro. Los barridos (migrar todos los
tenants, precalentar, la lista de tenants en la consola y la CLI, el bucle de tareas
por tenant) saltan la fila y la reportan.

```bash
cargo run -- check-tenants                                # lista filas ilegibles (falla) y grafías antiguas
cargo run -- repair-tenant acme --storage-mode schema     # reescribe el valor malo
cargo run -- repair-tenant globex                         # reescribe una grafía antigua como `pg`
```

`repair-tenant` lee la fila como texto en bruto y solo corrige un valor ilegible o
una grafía antigua; nunca mueve un tenant a otro modo.
