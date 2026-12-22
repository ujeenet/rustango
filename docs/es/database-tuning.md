# Ajuste de la base de datos

Cada conexión a la base de datos que hace tu aplicación sale de un
**pool**: un conjunto de conexiones que se mantienen abiertas y se
reparten entre las peticiones. Los valores por defecto del pool los
elige el driver, no tu carga de trabajo, y en la mayoría de despliegues
en producción son incorrectos en al menos un aspecto.

Esta página explica qué hace cada parámetro, qué falla si lo dejas como
está, y dónde configurarlo. Para el panorama completo (allocator, threads
workers, middleware, cómo medir), mira
[Hacer Rustango rápido en axum](speed-tuning.md).

## Dónde está la base de datos

Antes de que el pool pueda abrir algo, la app necesita una dirección. Dala por
partes, como variables de entorno o en `[database]`:

| Variable | Clave en `[database]` | Qué es |
|---|---|---|
| `DB_DRIVER` | `driver` | `postgres` (por defecto), `mysql` (también MariaDB) o `sqlite` |
| `DB_HOST` | `host` | El nombre o la dirección IP del servidor. Un valor que empieza por `/` es un socket: una carpeta en PostgreSQL, un archivo en MySQL |
| `DB_PORT` | `port` | Sin definir: 5432 en PostgreSQL, 3306 en MySQL |
| `DB_USER` | `user` | El usuario |
| `DB_PASSWORD` | `password` | Escrita tal cual, también con `@` y `/`: no hay que escapar nada |
| `DB_PASSWORD_FILE` | `password_file` | Un archivo que contiene la contraseña, como hacen los secrets de Docker y Kubernetes. Define este o la contraseña, no ambos |
| `DB_NAME` | `name` | La base de datos. En SQLite, la ruta del archivo |
| `DB_PARAMS` | `params` | Opciones extra, como `sslmode=require` |

O dala en una sola línea: `DATABASE_URL`, o `url` en `[database]`. En esa forma
tienes que escapar tú los caracteres especiales de la contraseña.

**¿Cuál se usa?** Rustango mira en tres sitios y toma el primero que tiene una
dirección:

1. `DB_*` y `DATABASE_URL`
2. `RUSTANGO__DATABASE__HOST`, `RUSTANGO__DATABASE__URL` y las demás
3. `[database]` en los archivos de settings. El nivel prod rechaza una dirección
   aquí, y junto a `RUSTANGO__DATABASE__*` solo toma el `driver` del archivo

Si un sitio tiene las partes y también una URL, ganan las partes cuando están
**completas**:

| La URL es de | Completas significa |
|---|---|
| PostgreSQL | `DB_HOST`, `DB_USER` y `DB_NAME` |
| MySQL o SQLite | las mismas tres y `DB_DRIVER` |
| cualquiera, y quieres SQLite | `DB_DRIVER=sqlite` y `DB_NAME` |

Las partes también deben cubrir lo que tiene la URL:

- una contraseña en la URL: define también `DB_PASSWORD` o `DB_PASSWORD_FILE`;
- una URL que exige TLS (`sslmode=require` o más estricto, o un certificado):
  pon la opción de TLS también en `DB_PARAMS`.

Si falta una parte, se sigue usando la URL, y el aviso nombra la parte. Así, un
`DB_HOST` olvidado no puede enviar tu app, ni tus migraciones, a otra base de
datos. En ambos casos el log tiene un aviso que nombra la dirección en uso, sin
la contraseña, y `check --deploy` también lo muestra. `cargo run -- db:info` te
dice a qué estás conectado.

Sin ninguna URL, bastan `DB_USER` y `DB_NAME`, y el host es `localhost`.

**¿Y el archivo `.env`?** `rustango::env::load_dotenv()` lo lee al arrancar. Lo
que defines en la shell, o en el contenedor, manda más que el archivo:

| en la shell | en `.env` | se usa |
|---|---|---|
| `DATABASE_URL` | las partes | `DATABASE_URL` |
| todas las partes | `DATABASE_URL` | las partes |
| `DB_NAME=other` | todas las partes | las partes, con el nombre `other` |
| `DB_PASSWORD` | las demás partes | todas juntas |

Así, `DATABASE_URL=… cargo run -- migrate` cambia la base de datos que nombras,
diga lo que diga el archivo `.env`.

> **¿Cargas `.env` con otro crate?** Entonces Rustango no puede ver qué valores
> vienen del archivo, y los trata todos como definidos en la shell. Las partes
> del archivo ganan entonces a una `DATABASE_URL` que escribas.

## Por qué ajustarlo

Cuatro fallos, cada uno causado por un valor por defecto distinto:

**Tu décima petición simultánea espera.** El pool por defecto del driver
mantiene **10** conexiones. La petición once no falla: *hace cola*, y tu
latencia p99 sube mientras la CPU está ociosa. Nada en los logs dice
«pool agotado»; solo ves peticiones lentas.

**Una base de datos inalcanzable tumba el servidor entero.** Cuando no se
puede obtener una conexión, quien la pide espera. El valor por defecto
del driver son 30 segundos, que es una cifra de herramienta por lotes: en
la ruta de una petición significa que un worker queda bloqueado medio
minuto por petición, así que la caída de *una* base de datos satura todos
los workers y se lleva por delante superficies que ni la tocan. Por eso
rustango usa **5 segundos**.

**Las conexiones mueren en silencio y la paga la petición siguiente.** Un
balanceador, un cortafuegos o el propio
`idle_in_transaction_session_timeout` de PostgreSQL cierra una conexión
que lleva rato inactiva. Tu pool no se entera. La siguiente petición que
la toma prestada recibe un *broken pipe*, de forma intermitente y con
poco tráfico, que es el tipo de error más difícil de reproducir.

**Un failover o una rotación de credenciales no surte efecto.** Las
conexiones en pool son de vida larga por diseño. Tras un failover, o tras
rotar una contraseña, un pool puede seguir usando conexiones abiertas
contra el servidor antiguo o con las credenciales antiguas hasta que algo
las cierre.

## Dónde configurarlo

Tres sitios. **Gana el que está más arriba**, de modo que una anulación
de emergencia en el despliegue nunca necesite un *push* de configuración
ni reiniciar tu canalización de configuración.

| | dónde | para qué |
|---|---|---|
| 1 | variables de entorno | anulaciones por despliegue, gestores de secretos, reajuste de emergencia |
| 2 | `[database]` en tu nivel de settings | los valores con los que tu proyecto funciona normalmente, en control de versiones |
| 3 | valores por defecto del framework | lo que obtienes si no configuras nada |

### En un nivel de settings

Los settings viven en `config/*_settings.toml`, un archivo por entorno.
Pon los valores en el nivel al que pertenecen: los de desarrollo en
`dev_settings.toml`, los de producción en `prod_settings.toml`:

```toml
[database]
pool_max_size             = 50
pool_min_size             = 5
pool_acquire_timeout_secs = 5
pool_idle_timeout_secs    = 600
pool_max_lifetime_secs    = 1800
```

### Como variables de entorno

Cada parámetro tiene una anulación por entorno, que tiene prioridad sobre
el TOML:

```bash
RUSTANGO_DB_MAX_CONNECTIONS=50
RUSTANGO_DB_MIN_CONNECTIONS=5
RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS=5
RUSTANGO_DB_IDLE_TIMEOUT_SECS=600
RUSTANGO_DB_MAX_LIFETIME_SECS=1800
```

Un valor que no sea un entero positivo se **ignora con una advertencia**
en lugar de obedecerse: una errata no debe poner un límite a cero en
silencio, ni tampoco abortar el arranque.

### Una regla de orden

Los settings los aplica a los pools `Cli::with_settings(...)`. Llámalo
**antes** de que nada abra una conexión. Un pool construido antes
funciona con los valores del entorno, y el framework registra una
advertencia diciendo a cuántos pools le ha pasado, en vez de dejar que lo
descubras bajo carga.

## Los parámetros

| setting | variable de entorno | por defecto | qué hace |
|---|---|---|---|
| `pool_max_size` | `RUSTANGO_DB_MAX_CONNECTIONS` | 10 (driver) | Máximo de conexiones que abrirá el pool. Las peticiones de más hacen cola. |
| `pool_min_size` | `RUSTANGO_DB_MIN_CONNECTIONS` | 0 (driver) | Conexiones que siguen abiertas aunque estén ociosas. |
| `pool_acquire_timeout_secs` | `RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS` | 5 | Cuánto espera quien pide una conexión antes de fallar. |
| `pool_idle_timeout_secs` | `RUSTANGO_DB_IDLE_TIMEOUT_SECS` | 10 min (driver) | Cierra conexiones que llevan este tiempo ociosas. |
| `pool_max_lifetime_secs` | `RUSTANGO_DB_MAX_LIFETIME_SECS` | 30 min (driver) | Cierra conexiones con esta antigüedad, se usen o no. |
| `pool_test_before_acquire` | `RUSTANGO_DB_TEST_BEFORE_ACQUIRE` | `false` | Hace ping a cada conexión antes de entregarla. Desactivado, solo se hace ping a las conexiones inactivas más de `RUSTANGO_DB_IDLE_PING_SECS`. |
| `pool_idle_ping_secs` | `RUSTANGO_DB_IDLE_PING_SECS` | 30 | Con el ping desactivado, hace ping a una conexión inactiva al menos este tiempo antes de entregarla. |
| `sqlite_synchronous` | `RUSTANGO_DB_SQLITE_SYNCHRONOUS` | `normal` con WAL | Solo SQLite: `off`, `normal`, `full` o `extra`. Ver abajo. |
| `sqlite_memory_stats` | `RUSTANGO_DB_SQLITE_MEMORY_STATS` | `false` | Solo SQLite: mantener las estadísticas de memoria de SQLite. Ver abajo. |
| `sqlite_checkpoint_ms` | `RUSTANGO_DB_SQLITE_CHECKPOINT_MS` | 1000 | Solo SQLite: cada cuánto un pool sobre archivo hace checkpoint de su WAL; `0` lo desactiva. Ver abajo. |

El pool es el propio de rustango (`rustango::sql::DbPool`), sobre los drivers
de sqlx. Una conexión vuelve a él sin ping; ver [Los tipos de pool](#los-tipos-de-pool).

Dejar un parámetro sin configurar no es lo mismo que ponerlo a cero. Sin
configurar significa *se aplica el valor por defecto del driver*: el
comportamiento que tenías antes de que el parámetro existiera.

### `pool_max_size`

El techo del trabajo simultáneo contra la base de datos. Súbelo cuando
las peticiones hagan cola esperando conexiones; el síntoma es latencia
que crece con el tráfico mientras la base de datos no está ocupada.

**Es un techo, no un objetivo**: el pool abre conexiones según demanda y
solo hasta ese número.

La restricción importante está al *otro* lado: tu servidor de base de
datos tiene su propio límite de conexiones (`max_connections` de
PostgreSQL, típicamente 100). La suma de todos los pools de todas las
réplicas debe quedar por debajo, o se rechazarán conexiones nuevas. Diez
pods con `pool_max_size = 50` son 500 conexiones contra un servidor que
permite 100.

### `pool_min_size`

Conexiones que siguen abiertas aunque nadie las use. El objetivo es la
latencia: con `0`, la primera petición tras un rato de calma paga el
viaje completo de TCP, TLS y autenticación antes de ejecutar consulta
alguna.

Dimensiónalo para tu carga base, no para el pico. Las conexiones abiertas
también cuestan recursos en el servidor.

### `pool_acquire_timeout_secs`

Cuánto espera quien pide una conexión antes de rendirse, cubriendo
**tanto** abrir una nueva **como** hacer cola por una libre.

Este parámetro decide cómo se comporta tu aplicación cuando la base de
datos no responde. Demasiado alto y los workers se bloquean contra una
base de datos que nunca contestará; demasiado bajo y un pico de tráfico
legítimo —donde hacer cola es trabajo real y productivo— se convierte en
errores.

Los 5 segundos por defecto son deliberadamente más estrictos que los 30
del driver. Súbelo si tienes consultas largas y un pool saturado pero
sano; bájalo si prefieres rechazar carga rápido.

### `pool_idle_timeout_secs`

Cierra conexiones que han estado sin usar. Ponlo **por debajo** del
tiempo de inactividad más corto que haya en el camino entre tu aplicación
y la base de datos: un balanceador, un proxy, la tabla de conexiones de
un cortafuegos, o los propios timeouts del servidor. Si algo cierra la
conexión antes, tu pool reparte una conexión muerta.

10 minutos es un punto de partida habitual.

### `pool_max_lifetime_secs`

Cierra conexiones a partir de cierta antigüedad, estén sanas o no. Es el
parámetro que hace que los failover y las rotaciones de credenciales
surtan efecto de verdad: sin él, un pool puede seguir hablando con el
servidor al que se conectó al arrancar.

30 minutos es un punto de partida habitual. Menos si obtienes
credenciales de un gestor de secretos con una vigencia corta.

## Los backends no son iguales

**SQLite no es un servidor**, y dimensionar el pool no significa lo
mismo. SQLite serializa los escritores de forma global —un escritor cada
vez, sea cual sea el tamaño del pool—, así que subir `pool_max_size` añade
concurrencia de lectura pero nunca de escritura. Una base de datos en
memoria es una sola base compartida por todas las conexiones del pool:
`sqlite::memory:` y `?mode=memory` activan ambos la caché compartida.
Solo `cache=private` da a cada conexión su propia base vacía.

**Los commits de SQLite con WAL usan `synchronous = NORMAL`** salvo que
defina `sqlite_synchronous`. Así un commit se ahorra su `fsync` y las
escrituras son mucho más rápidas. Un fallo de la app no pierde nada. Un
corte de luz o un fallo del sistema operativo puede perder los últimos
commits, pero no corrompe el archivo. Use `full` cuando toda escritura
confirmada deba sobrevivir a un corte de luz.

**Las estadísticas de memoria de SQLite están desactivadas.** Activadas,
cada reserva de memoria de SQLite toma un bloqueo compartido por todo el
proceso, y un endpoint de listado con carga pasa la mayor parte del tiempo
esperándolo. rustango las desactiva al arrancar, en `configure_pools` (que
llama `Cli::with_settings`), salvo que ya se hubiera abierto un pool de
SQLite. Use `sqlite_memory_stats = true` si lee `sqlite3_memory_used`. Una
app que abre SQLite por su cuenta antes, o que nunca llama a
`configure_pools`, puede compilar SQLite con
`LIBSQLITE3_FLAGS=-DSQLITE_DEFAULT_MEMSTATUS=0`. Una aplicación sin `Cli`, como
[una en actix-web](actix-web.md#paso-3-primero-los-ajustes-del-pool), llama a
`configure_pools` ella misma antes de su primer `Pool::connect`.

**SQLite lee `"x"` solo como nombre.** Por defecto, SQLite toma un nombre
entre comillas dobles que no es una columna como la cadena `'x'`, así que
una consulta sobre una columna borrada devolvería el nombre como valor.
Cuando se construye un pool de SQLite de rustango, rustango lo desactiva en
cada conexión SQLite del proceso: esa consulta falla con `no such column`.
En SQL crudo, ponga las cadenas entre comillas simples.

**Un pool de SQLite sobre archivo hace checkpoint de su WAL.** Con
escrituras continuas, el checkpoint propio de SQLite nunca encuentra un
momento para reiniciar el WAL, y el archivo crece sin límite. Cada segundo,
mientras el WAL supera 4 MB, el pool lo copia a la base de datos sin tomar
el bloqueo de escritura. Por encima de 64 MB (el `journal_size_limit` que
fija) trunca el WAL: eso retiene las escrituras como mucho 100 ms, y un
truncado bloqueado se reintenta en el siguiente ciclo. Cuesta una conexión
y un hilo por pool mientras hay escrituras; la conexión se cierra tras 30
ciclos inactivos. Los pools de tenants en SQLite hacen lo mismo, y usan WAL
y `synchronous` igual que el pool del registro.

**PostgreSQL y MySQL** imponen un límite de conexiones del lado del
servidor. Dimensiona tus pools contra ese presupuesto sumando todas las
réplicas, y recuerda que los *poolers* como PgBouncer cambian las
cuentas.
PgBouncer mantiene un pool de servidor por usuario, y los tenants en modo esquema inician sesión con sus propios roles, así que limita el total con `max_db_connections`, no solo con `default_pool_size`.

**Nombrar el backend.** `[database] backend` acepta `"postgres"`, `"mysql"` o `"sqlite"`. Rara vez lo necesitas: si lo omites, el backend se lee del esquema de la URL. Es una promesa, no un interruptor. La URL sigue decidiendo a qué se conecta la app, y `check --deploy` avisa de un `backend` que la contradice. También avisa cuando `backend` no es `postgres` y la feature `tenancy` está activa, porque los tenants en modo esquema necesitan Postgres.

```toml
[database]
backend = "postgres"
```

## Los tipos de pool

`rustango::sql::Pool`, el handle que toma cada llamada del ORM, contiene el pool
propio de rustango sobre los drivers de sqlx. Solo necesitas el pool tipado
cuando llamas a sqlx tú mismo, tienes una conexión cruda o construyes un pool a mano.

| Tipo | Qué es |
|---|---|
| `DbPool<DB>` | El pool. Clonarlo es barato y lo comparte. `&DbPool` ejecuta consultas de sqlx. |
| `PgPool` / `MySqlPool` / `SqlitePool` | `DbPool` para un backend (feature `postgres` / `mysql` / `sqlite`). |
| `DbPoolOptions<DB>` (`PgPoolOptions`, …) | El builder. Los mismos nombres de métodos que `PoolOptions` de sqlx. |
| `DbConn<DB>` | Una conexión prestada. Se desreferencia a la conexión del driver (`sqlx::PgConnection`, …) y vuelve al pool al soltarla. |
| `DbTx<'_, DB>` | Una transacción sobre una conexión: `commit()` o `rollback()`. Se desreferencia a la conexión del driver. |

`Pool::connect(url)` y `Pool::connect_from_env()` construyen el pool con los
ajustes de `[database]` de arriba. Para construir uno tú mismo, usa las opciones
y convierte el resultado en un `Pool` con `From`:

```rust
use std::time::Duration;
use rustango::sql::{Pool, SqlitePool, SqlitePoolOptions};

let typed: SqlitePool = SqlitePoolOptions::new()
    .max_connections(4)
    .acquire_timeout(Duration::from_secs(5))
    // Se ejecuta en cada conexión nueva. Un error la descarta y lo intenta de nuevo.
    .after_connect(|conn| Box::pin(async move {
        sqlx::query("PRAGMA foreign_keys = ON").execute(&mut *conn).await?;
        Ok(())
    }))
    .connect("sqlite::memory:")
    .await?;

// `&typed` es un ejecutor de sqlx.
let (one,): (i64,) = sqlx::query_as("SELECT 1").fetch_one(&typed).await?;

// Una conexión para varias consultas. Pasa `&mut conn`, no `&mut *conn`.
let mut conn = typed.acquire().await?;
sqlx::query("CREATE TABLE note (id INTEGER PRIMARY KEY, body TEXT)").execute(&mut conn).await?;
drop(conn);

// Una transacción: sus consultas van por `&mut *tx`.
let mut tx = typed.begin().await?;
sqlx::query("INSERT INTO note (body) VALUES ('hi')").execute(&mut *tx).await?;
tx.commit().await?;

// El ORM toma el `Pool`; `as_sqlite()` vuelve a prestar el pool tipado.
let pool = Pool::from(typed);
assert!(pool.as_sqlite().is_some());
```

Un pool construido así solo recibe lo que dice su URL. `Pool::connect` y las
variantes tipadas `Pool::connect_postgres` / `connect_mysql` / `connect_sqlite`
también aplican los ajustes de `[database]` y, en SQLite, activan las claves
foráneas, un busy timeout de 5 s, WAL para un archivo y el ajuste `synchronous`.
Úsalas salvo que necesites un hook o un tamaño propio.

**Opciones y sus valores por defecto.** `DbPoolOptions::new()` parte de estos.
`Pool::connect` cambia el timeout de adquisición a 5 s y aplica los ajustes de
`[database]` encima.

| Método | Por defecto | Qué hace |
|---|---|---|
| `max_connections(n)` | 10 | Máximo de conexiones abiertas a la vez. `0` se lee como 1. |
| `min_connections(n)` | 0 | Conexiones que se mantienen abiertas en reposo. Limitado a `max_connections`. |
| `acquire_timeout(d)` | 30 s | Cuánto espera un préstamo, incluidas la cola y la conexión. |
| `idle_timeout(d)` | 10 min | Cierra una conexión inactiva durante este tiempo. `None` la mantiene. |
| `max_lifetime(d)` | 30 min | Cierra una conexión de esta edad. `None` la mantiene. |
| `test_before_acquire(on)` | `false` | Hace ping a cada conexión antes de un préstamo. |
| `idle_ping_after(d)` | 30 s | Sin la prueba, solo hace ping a una conexión inactiva durante este tiempo. |
| `after_connect(f)` | ninguno | Ejecuta `f(&mut conn)` en cada conexión nueva. |

`connect(url)` abre `min_connections` (al menos una), así que una dirección mala
falla ahí. `connect_lazy(url)` conecta en el primer uso. En el pool, `size()`,
`num_idle()`, `options()`, `connect_options()`, `set_connect_options(..)` (las
conexiones nuevas usan credenciales nuevas), `try_acquire()` y `close()` hacen lo
que dice su nombre.

**Devolver una conexión.** Una conexión vuelve sin ping, lo que reduce a la mitad
los viajes de ida y vuelta de una consulta corta. Se cierra en lugar de reutilizarse cuando:

- su consulta se canceló mientras el driver esperaba al servidor;
- una `DbTx` se soltó mientras su `commit` o `rollback` estaba en curso;
- llamaste a `conn.close_on_drop()`. Llámalo tras un `BEGIN` crudo, o después de
  cambiar estado de sesión (`SET ...`) que el siguiente llamador no debe ver.

Una que quedó entre filas de un resultado, o que se usó con un `&mut *conn` sin
más, recibe antes un ping, que la vacía. Una `DbTx` soltada sin `commit` ni
`rollback` se revierte con ese ping y la conexión se conserva, así que una base
SQLite en memoria o adjunta en ella sobrevive; un rollback fallido la cierra.
`conn.detach()` saca la conexión del
driver del pool para siempre.

**Errores.** `acquire` y `begin` devuelven `sqlx::Error`: `PoolTimedOut` tras el
timeout de adquisición, `PoolClosed` tras `close()`, o el error de conexión del
driver. `Pool::connect` devuelve `PoolError`: `UnsupportedScheme`,
`FeatureNotEnabled` (el backend de la URL no está compilado) o `Connect` (con un
`ConnectDiagnosis`).

**Qué cambia respecto al pool de sqlx.** `after_connect` toma un argumento
(`|conn|`). No hay `before_acquire` ni `after_release`: usa
`test_before_acquire` o `idle_ping_after`. `sqlx::Acquire` no está implementado:
llama a `pool.acquire()` o `conn.begin()`. `From<sqlx::PgPool> for Pool` ya no
existe. Ver [UPGRADING](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md).

**Backends.**

- PostgreSQL: `sqlx::postgres::PgListener` necesita un pool de sqlx. Constrúyele
  un pool `sqlx::postgres::PgPoolOptions` con una conexión a partir de `pg.connect_options()`.
- MySQL: nada cambia.
- SQLite: un pool en memoria mantiene una conexión extra abierta, para que la
  base sobreviva a las conexiones que sueltas. Un pool sobre archivo ejecuta el
  checkpoint del WAL descrito arriba.

**Tenancy.** Los pools de tenant también son `DbPool`, construidos desde
`TenantPoolsConfig`, no desde `[database]`. `TenantDb::into_pool` convierte un
`DbPool<DB>` en un `Pool`. Si cambias tú mismo estado de sesión en una conexión
de tenant cruda, llama a `close_on_drop()` para que un préstamo posterior no lo herede.

## Las opciones de conexión son otra cosa

Los parámetros anteriores son del *pool*. Las opciones de una *conexión*
concreta —TLS, timeouts de conexión, el nombre de aplicación que ve el
servidor— viajan en la URL de conexión:

```
postgres://user:pw@host:5432/db?sslmode=require&connect_timeout=10&application_name=myapp
mysql://user:pw@host:3306/db?ssl-mode=REQUIRED
sqlite://./dev.db?mode=rwc
```

Se pasan tal cual al driver, así que funciona todo lo que acepte su
analizador de URL.

**Los inicios de sesión de MySQL con `caching_sha2_password` (el valor por defecto de MySQL 8) necesitan TLS**: Rustango compila el driver sin intercambio de claves RSA, así que con `ssl-mode=DISABLED` se rechaza un login que el servidor no tiene en caché (tras un reinicio o un cambio de contraseña). Mantén el valor por defecto `PREFERRED`, o `REQUIRED`. Los pools de MySQL fijan la collation de la conexión en `utf8mb4_unicode_ci`; añade `collation=…` a la URL para otra.

## Pools de tenant

En una aplicación multi-tenant, cada tenant en modo base de datos tiene
su propio pool, y esos se configuran aparte mediante `TenantPoolsConfig`
—consulta [Ajuste de pools de tenant](manage.md) en la guía de `manage`—.
Sus valores por defecto difieren de los del pool principal; en concreto,
el timeout de adquisición de los tenants es más generoso (30 segundos), algo que
conviene revisar si ejecutas muchos tenants contra bases de datos que
pueden caerse de forma independiente.
