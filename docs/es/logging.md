# Registro de logs

Los logs son la forma en que una aplicación en ejecución cuenta lo que hizo.
**Rustango** se apoya en [`tracing`](https://docs.rs/tracing) — la misma forma
que una configuración de logging clásica, pero estructurada:
un evento lleva campos con nombre (`status=500`, `tenant=acme`) en lugar de una
frase ya formateada, de modo que un agregador de logs puede filtrar por ellos.

Un proyecto generado con el scaffolder ya registra logs. Esta página trata de lo
que se ajusta: qué nivel, qué subsistemas, qué formato, a dónde va la salida, y
cómo distinguir el tráfico de un inquilino del de otro.

> **¿Nuevo en **Rustango**?** El [glosario](glossary.md) cubre los bloques de
> construcción del framework. El vocabulario de logging — *nivel*, *target*,
> *span* — se explica en esta página a medida que aparece.

> **Fuente:** `rustango::logging` (`setup`, `setup_for_env`, `Setup`,
> `Rotation`, `DEFAULT_FILTER`) — el módulo no está tras una feature, pero todo
> instalador necesita la feature `runtime`. `Setup::from_settings` necesita
> además `config`. `rustango::middleware::access_log`, `rustango::middleware::tenant_log`,
> `rustango::middleware::tracing_layer` y `rustango::middleware::request_id` necesitan `manage`,
> `admin` **o** `tenancy`.
>
> **Versión ejecutable:** los ajustes y valores por defecto de aquí están
> fijados por
> [`logging_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/logging_doc.rs)
> (`cargo test -p rustango --test logging_doc`), el sumidero a fichero por
> [`logging_file_appender_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/logging_file_appender_live.rs),
> y el campo de inquilino del log de acceso por
> [`access_log_tenant_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/access_log_tenant_sqlite_live.rs).

## Tabla de contenidos

- [Lo que ya tienes](#lo-que-ya-tienes)
- [Niveles y el filtro que los elige](#niveles-y-el-filtro-que-los-elige)
- [Targets: nombrar el subsistema](#targets-nombrar-el-subsistema)
- [Elegir un formato](#elegir-un-formato)
- [Configurar el logging desde los ajustes](#configurar-el-logging-desde-los-ajustes)
- [Escribir a un fichero](#escribir-a-un-fichero)
- [El log de acceso](#el-log-de-acceso)
- [¿De qué inquilino era?](#de-qué-inquilino-era)
- [Métricas para Prometheus](#métricas-para-prometheus)
- [Spans de petición y OpenTelemetry](#spans-de-petición-y-opentelemetry)
- [Logging en los tests](#logging-en-los-tests)
- [No sale nada](#no-sale-nada)

---

## Métricas para Prometheus

Prometheus es una herramienta que visita una página de números cada pocos segundos y dibuja gráficas con ellos. `MetricsRegistry` reúne contadores (números que solo suben), gauges (números que suben y bajan, como el indicador de gasolina) e histogramas (cuánto tardó algo), y `metrics_router` los sirve en `/metrics`.

```rust
use rustango::auth::access::RouteAccess;
use rustango::metrics::{metrics_router, MetricsRegistry};

let reg = MetricsRegistry::new();
let app = axum::Router::new().merge(metrics_router(reg.clone(), RouteAccess::allow_anonymous()));

reg.counter("http_requests_total", &[("path", "/api/posts"), ("status", "200")]).inc();
reg.histogram("http_request_duration_seconds", &[("path", "/api/posts")]).observe(0.024);
```

Debes decir quién puede leer `/metrics`. `RouteAccess::allow_anonymous()` deja entrar a cualquiera que llegue al puerto, así que sírvelo en un puerto interno; `RouteAccess::superuser()` (con `tenancy`) exige un superusuario con sesión. Los buckets del histograma van de 5 ms a 10 s. No hay summaries: calcula los cuantiles en Prometheus. `metrics_router` necesita la feature `admin`.

### Gauges

Usa un gauge para lo que es verdad ahora mismo: jobs en espera, conexiones abiertas, espacio libre en disco.

```rust
// Ponle un valor cuando sabes el número.
let depth = reg.gauge("queue_depth", &[("queue", "mail")]);
depth.set(12.0);

// O cuenta lo que llega y se va.
let open = reg.gauge("uploads_open", &[]);
open.inc(); // empieza una subida
open.dec(); // termina
```

`/metrics` muestra entonces:

```text
# TYPE queue_depth gauge
queue_depth{queue="mail"} 12
# TYPE uploads_open gauge
uploads_open 0
```

- Un gauge empieza en 0 y puede bajar de 0. `value()` lo lee.
- El mismo nombre y las mismas etiquetas te dan el mismo gauge, así que puedes volver a pedirlo en cualquier sitio.
- Llama a `dec()` en todas las salidas, también tras un error. Si falta uno, el número queda demasiado alto hasta reiniciar.
- Cada proceso tiene sus propios gauges. Con tres servidores, súmalos en Prometheus: `sum(uploads_open)`.
- Usa un contador para lo que solo crece, como las peticiones servidas. Da nombres distintos al gauge y al contador.

---

## Lo que ya tienes

`#[rustango::main]` instala un subscriber antes de que corra tu código. Un
proyecto generado lo recibe gratis, y por eso `cargo run` imprime logs sin
ninguna llamada de configuración:

```rust,ignore
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Aquí ya hay instalado un subscriber `tracing_subscriber::fmt`.
    rustango::manage::Cli::new().api(urls::api()).run().await
}
```

Usa `RUST_LOG` cuando está definida, e `info,sqlx=warn` cuando no — el valor de
`rustango::logging::DEFAULT_FILTER`. Ese valor por defecto es deliberado: sqlx
registra cada sentencia en `info`, así que un `info` sin filtrar entierra tus
propios eventos bajo el SQL.

Para logs JSON define `RUSTANGO__LOGGING__FORMAT=json` (también `pretty`, `compact`,
`full`). Igual que `RUST_LOG`, se lee del entorno o, si no, de `./.env`.

Para configurar algo más que el nivel, instala tú el subscriber. Todos los
instaladores son idempotentes (`try_init` por debajo), así que una llamada de
más no hace nada en lugar de provocar un panic:

```rust,ignore
fn main() {
    rustango::logging::setup();   // full, filtro de entorno, "info,sqlx=warn"
    // ...
}
```

## Niveles y el filtro que los elige

Cinco niveles, del más ruidoso al más silencioso: `error`, `warn`, `info`,
`debug`, `trace`. Un filtro indica el máximo detalle que quieres, global o por
módulo:

```sh
RUST_LOG=info                                  # todo desde info hacia arriba
RUST_LOG=debug,sqlx=warn,hyper=warn            # debug para ti, dependencias calladas
RUST_LOG=warn,rustango::tenancy=debug          # un subsistema, a todo volumen
RUST_LOG=rustango=info                         # solo el framework
```

Define el valor de reserva para cuando `RUST_LOG` no esté — que es la mayoría de
los despliegues en producción, donde el filtro pertenece a la configuración y no
al entorno:

```rust,ignore
rustango::logging::Setup::new()
    .with_default_env_filter("info,sqlx=warn,hyper=warn")
    .install();
```

`RUST_LOG` siempre gana a ese valor de reserva. No hay forma de configurar un
filtro que el entorno no pueda sobrescribir, por diseño — quien depura un
incidente en vivo no debería tener que desplegar una compilación.

**Qué nivel esperar y dónde.** Los eventos `warn` del framework suelen compartir
una forma que merece una alerta: *rustango hizo algo distinto de lo que pediste*.
Un `format` desconocido en los ajustes, una cláusula de índice descartada porque
el backend no puede expresarla, una ruta de admin que colisionó y se omitió, una
llamada a `update` con la lista de campos vacía — todas continúan, y el `warn` es
la única señal de que lo hicieron.

## Targets: nombrar el subsistema

Cada evento lleva un **target**, y es contra eso que casa
`RUST_LOG=<target>=<nivel>`. Los eventos del framework viven bajo la raíz
`rustango::`, así que `RUST_LOG=rustango=warn` los alcanza todos:

| Target | Qué cubre |
|---|---|
| `rustango::admin` | Rutas y registro del admin |
| `rustango::admin::audit` | Escrituras del log de auditoría |
| `rustango::admin::sso` | SSO del admin |
| `rustango::atomic_request` | Una transacción de petición que perdió un conflicto (503), o una escritura rechazada para un tenant sin resolver |
| `rustango::cache` | Backends de caché |
| `rustango::cache_page` | Middleware de caché de página |
| `rustango::cors` | Decisiones de política CORS |
| `rustango_dynmodels` | Modelos en tiempo de ejecución: una vista con sus propios codenames que la comprobación de codenames del router sigue bloqueando |
| `rustango::email::smtp` | Transporte SMTP |
| `rustango::email_jobs` | Dos colas en una tabla de jobs con mailers distintos |
| `rustango::error` | La causa de un 5xx, que el cuerpo de la respuesta omite |
| `rustango::errors` | Una plantilla de página de error que no se renderizó, o un directorio de plantillas que no cargó |
| `rustango::http` | Una renovación fallida del token de acceso de una API llamada |
| `rustango::http::errors` | Un error del framework renderizado en el formato de error de la app (`debug`) |
| `rustango::auth` | Una fila de auditoría de una acción de cuenta, como un cambio de contraseña, que no se escribió |
| `rustango::auth_flows` | Enlaces de autenticación de un solo uso rechazados por el caché |
| `rustango::aead` | Una clave secreta anterior vacía, o una clave de desarrollo que no se puede guardar |
| `rustango::hmac_auth` | Configuración de la autenticación HMAC de peticiones |
| `rustango::humanize` | Filtros de humanize |
| `rustango::i18n` | Claves de traducción que no se guardan en la base de datos, recargas del catálogo fallidas |
| `rustango::jobs` | Colas de trabajos en segundo plano |
| `rustango::jobs::pg` | Cola de trabajos en base de datos: arranque, errores al recoger, una tabla sin su columna `context` |
| `rustango::jobs::runs` | Historial de ejecuciones: una fila que no se escribió, una limpieza que falló |
| `rustango::jti_store` | El almacén en memoria de revocaciones JWT está lleno |
| `rustango::login` | Estado de limitación y bloqueo de login que la purga de un tenant no pudo borrar |
| `rustango::logging` | Avisos del propio subsistema |
| `rustango::manage` | Verbos de `manage` |
| `rustango::mcp` | Un skill recibió una herramienta que este proceso no ha registrado |
| `rustango::media::auth` | Rechazos de autorización del router de medios |
| `rustango::messages` | Mensajes flash |
| `rustango::migrate` | Ejecutor de migraciones |
| `rustango::object_permissions` | Límite de escaneo del hook `"view"` alcanzado en una lista |
| `rustango::outbound` | Llamadas salientes verificadas (SSO, Slack, webhooks) |
| `rustango::passkey` | Desafíos de passkey rechazados por el caché |
| `rustango::passwords` | Actualización de hashes de contraseña al iniciar sesión |
| `rustango::rate_limit` | Limitación de tasa |
| `rustango::real_ip` | Cabeceras reenviadas sin proxies de confianza |
| `rustango::request_timeout` | Timeout por petición |
| `rustango::scheduler` | Cron / tareas programadas |
| `rustango::security_stores` | Almacenes de seguridad que cuentan por proceso al arrancar, y un Redis de `[cache]` inalcanzable |
| `rustango::semaphore` | Permisos de un `Semaphore` que no se pudieron renovar o se perdieron |
| `rustango::server` | Arranque y apagado del servidor |
| `rustango::session` | Archivos de clave de sesión y secretos: cargados, generados, permisos restringidos |
| `rustango::shutdown` | Manejo de señales y hooks de apagado |
| `rustango::sql` | Ejecución de consultas |
| `rustango::sql::pool` | Pool de conexiones: pings fallidos, errores de `after_connect`, checkpoints WAL de SQLite |
| `rustango::sql::lock` | Cláusulas de bloqueo de fila |
| `rustango::sql::temp` | Limpieza de tablas temporales de una `TempConn` sin terminar |
| `rustango::sse` | Eventos de `KeyedEventBus` de otro proceso que no se pudieron leer |
| `rustango::sse::pg` | `ClusterEventBus::connect_postgres`: una conexión `LISTEN` perdida o fallida |
| `rustango::sse::table` | `ClusterEventBus::table`: consultas fallidas y eventos con una firma incorrecta |
| `rustango::sso` | Enlace de cuentas SSO |
| `rustango::sso::landing` | Reglas de destino SSO: una regla saltada (solo id y tenant) o una tabla de reglas ilegible |
| `rustango::stamped_cache` | `StampedCache`: la caché compartida falló, o se perdió una invalidación |
| `rustango::static_files` | Montajes de archivos estáticos |
| `rustango::storage` | Discos de la configuración: un disco S3 sin claves |
| `rustango::template_views` | Vistas basadas en plantillas |
| `rustango::tenancy` | Multi-tenancy, general |
| `rustango::tenancy::admin` | Admin de inquilino |
| `rustango::tenancy::audit` | Cambios de inquilinos que no se pudieron escribir en el registro de auditoría |
| `rustango::tenancy::decommission` | Baja y purga de inquilinos |
| `rustango::tenancy::first_admin` | El primer admin de un inquilino nuevo y su enlace |
| `rustango::tenancy::login` | Campo de inicio de sesión de los usuarios del inquilino y comprobaciones de email |
| `rustango::tenancy::logins` | Logins de base de datos de los inquilinos: adopción, rotación, objetos definer |
| `rustango::tenancy::migrate_run` | Migraciones por inquilino |
| `rustango::tenancy::operation` | Purga y rotación de contraseña de inquilinos |
| `rustango::tenancy::operator_console` | Consola de operador |
| `rustango::tenancy::pools` | Ciclo de vida de los pools de inquilino |
| `rustango::tenancy::provision` | Aprovisionamiento de inquilinos |
| `rustango::tenancy::provision_webhook` | Webhooks de aprovisionamiento |
| `rustango::tenancy::resolver` | Resolución de inquilino |
| `rustango::tenancy::secrets` | Secretos sellados de inquilino |
| `rustango::tenancy::server_admin` | Bases de datos de inquilino en un servidor guardado |
| `rustango::tenancy::sso` | SSO de inquilino |
| `rustango::tenancy::sweep` | Barridos de retención |
| `rustango::tenancy::totp` | Dispositivos de dos factores de los usuarios del tenant y paso del código |
| `rustango::viewset` | ViewSets montados con escrituras abiertas |
| `rustango::workers` | `run-workers`: arranque y un latido periódico |

Los cambios en la consola van también a
`rustango::tenancy::operator_console::action`, un evento por cambio;
`RUST_LOG=rustango::tenancy::operator_console::action=info` muestra solo esos.

Esos son los targets de subsistema. Los demás eventos del framework fijan la
ruta de módulo donde se escribieron, lo que da la misma forma:
`rustango::access_log` y `rustango::tracing_layer` se alcanzan igual que las
filas de arriba y conservan su target cuando el código se mueve.

> **Un target es una cadena, no una ruta.** `target: "crate::cache"` compila sin
> problema y luego se queda en un espacio de nombres que ningún filtro casa.
> Cuarenta y ocho puntos de llamada habían derivado así antes de que
> [`tracing_targets.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/tracing_targets.rs)
> empezara a romper la compilación por ello. Si añades targets en tu propio
> código, usa el nombre real de tu crate.

## Elegir un formato

| Formato | Para qué | Cómo |
|---|---|---|
| `full` | El valor por defecto — una línea por evento, con contexto de span | por defecto |
| `pretty` | Desarrollo — multilínea, un campo por línea, ubicación en el código | `.with_format(Format::Pretty)` |
| `compact` | Desarrollo — línea única más concisa, campos de span al final | `.with_format(Format::Compact)` |
| `json` | Producción — un objeto por evento, para Loki / CloudWatch / Datadog | `.json()` |

Los cuatro se renderizan de forma distinta.

### Color

El color está activado cuando stdout es una terminal y desactivado cuando no lo
es — redirigir a un fichero o ejecutar en CI no necesita configuración. Se
respeta `NO_COLOR`. `json` y el sumidero a fichero nunca llevan color.

| `color` | Comportamiento |
|---|---|
| `auto` | Color si y solo si stdout es una terminal y `NO_COLOR` no está definida. El valor por defecto |
| `always` | Color incluso al redirigir |
| `never` | Nunca color |

```rust,ignore
rustango::logging::Setup::new()
    .json()
    .with_default_env_filter("info")
    .install();
```

O deja que decida el entorno. `setup_for_env()` lee `RUSTANGO_ENV` y elige JSON
cuando vale `prod` o `production`, y `full` en el resto de casos:

```rust,ignore
rustango::logging::setup_for_env();
```

Dos ajustes de presentación merecen la pena: `.with_line_numbers()` añade la
posición en el código (útil en desarrollo, ruidoso en producción), y
`.without_targets()` oculta la columna de target — hazlo solo si has renunciado
a filtrar por ella. `.with_thread_ids()` añade el id del hilo, y
`.with_color(Color::Never)` fija el color en código. Bajo
`#[rustango::main]` el color sigue siempre la regla `auto`, porque la macro
instala primero.

Un verbo de gestión (`dumpdata`, `migrate`, …) envía los registros de terminal
a stderr, para que su stdout quede limpio:
`cargo run -- dumpdata > fixtures.json` funciona. El servidor sigue
registrando en stdout.

> Cada valor de formato llega a su propio formateador. `compact` se aceptaba y
> luego se renderizaba como el valor por defecto — ya está corregido.

## Configurar el logging desde los ajustes

Todo lo anterior tiene equivalente en TOML, para que un despliegue cambie su
logging sin recompilar. La sección es `[logging]`:

```toml
# config/dev_settings.toml
[logging]
level             = "info,sqlx=warn"
format            = "pretty"
color             = "auto"
with_line_numbers = true
```

```toml
# config/prod_settings.toml
[logging]
level         = "info"
format        = "json"
file_dir      = "/var/log/myapp"
file_prefix   = "app"
file_rotation = "daily"
```

| Clave | Tipo | Por defecto | Notas |
|---|---|---|---|
| `level` | cadena | `info,sqlx=warn` | Sintaxis de `RUST_LOG`. Solo se usa si `RUST_LOG` no está definida |
| `format` | cadena | `full` | `full` / `pretty` / `compact` / `json`. Un valor desconocido cae en `full` con un `warn` |
| `color` | cadena | `auto` | `auto` / `always` / `never`. `auto` colorea solo una terminal y respeta `NO_COLOR` |
| `access_log` | bool | `true` | Una línea por petición, más el span que lleva `tenant` a los eventos del handler |
| `with_thread_ids` | bool | `false` | ID de hilo en cada evento |
| `with_line_numbers` | bool | `false` | Línea de código en cada evento |
| `without_targets` | bool | `false` | Ocultar la columna de target |
| `file_dir` | cadena | sin definir | Definirla activa el sumidero a fichero |
| `file_prefix` | cadena | `app` | Raíz del nombre de fichero |
| `file_rotation` | cadena | `daily` | `daily` / `hourly` / `minutely` / `never`. Un valor desconocido cae en `daily` con un `warn` |
| `file_only` | bool | `false` | Quitar stdout. No hace nada sin `file_dir` |

Se aplica con una llamada en la `Cli`:

```rust,ignore
rustango::manage::Cli::new()
    .with_settings_from_env()
    .with_logging()               // instala desde Settings.logging
    .api(urls::api())
    .run()
    .await
```

`with_logging()` es opcional — desactivado por defecto, para que un proyecto que
llama a `logging::setup()` por su cuenta no reciba un segundo instalador. El
orden en la cadena da igual: la instalación ocurre en `run()`, contra los
ajustes finales.

> **Dile a `#[rustango::main]` que se aparte.** La macro instala un subscriber
> antes incluso de construir el runtime, y todos los instaladores usan
> `try_init`, así que gana el primero. Pasa `logging = false` y el tuyo se
> instala antes:
>
> ```rust,ignore
> #[rustango::main(logging = false)]
> async fn main() -> Result<(), Box<dyn std::error::Error>> {
>     rustango::manage::Cli::new()
>         .with_settings_from_env()
>         .with_logging()
>         .run().await
> }
> ```
>
> Sin ello, la sección `[logging]` se lee y se descarta. Antes eso ocurría en
> silencio; ahora `install()` avisa por stderr y por `tracing` cuando encuentra
> un subscriber ya instalado.

Cualquier clave se puede sobrescribir por despliegue con una variable de
entorno, usando la sección y la clave como segmentos de ruta:

```sh
RUSTANGO__LOGGING__LEVEL=debug
RUSTANGO__LOGGING__FORMAT=json
```

Para construir el subscriber tú mismo desde la misma sección — cuando necesitas
el guard que devuelve, ver más abajo — usa `Setup::from_settings`:

```rust,ignore
let settings = rustango::config::Settings::load_from_env()?;
let _guard = rustango::logging::Setup::from_settings(&settings.logging).install();
```

## Escribir a un fichero

Los logs van a stdout salvo que pidas otra cosa, que es lo correcto en un
contenedor. Cuando necesitas ficheros, `with_file` escribe además en un appender
rotativo:

```rust,ignore
use rustango::logging::{Rotation, Setup};

let _guard = Setup::new()
    .json()
    .with_file("/var/log/myapp", "app", Rotation::Daily)
    .install();
```

Con `Daily` los ficheros quedan en `{dir}/{prefix}.YYYY-MM-DD`, y el directorio
se crea en la primera escritura. `Rotation` es `Daily`, `Hourly`, `Minutely` o
`Never`. Añade `.file_only()` para quitar la capa de stdout — para un worker sin
terminal o un proceso demonizado, donde nadie lee stdout de todos modos.

> **Mantén vivo el guard.** `install()` devuelve
> `Option<tracing_appender::non_blocking::WorkerGuard>` — `Some` cuando hay un
> sumidero a fichero configurado. El escritor de fichero no bloquea, así que un
> disco atascado no puede detener la atención de peticiones; el precio es que
> los eventos en búfer se vuelcan cuando el guard se destruye. Átalo a la vida
> del proceso (un `static`, un `OnceLock`, o un `let` en `main` que sobreviva a
> todo). `let _ = ...install();` lo destruye de inmediato y pierdes escrituras.
> `Cli::with_logging()` lo mantiene por ti.

## El log de acceso

Un evento por petición completada, con los campos que un operador busca:

```rust,ignore
use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt};

let app = router.access_log(AccessLogLayer::default());
```

```text
INFO rustango::access_log: http.request.method=GET url.path=/api/posts url.query=page=2 http.response.status_code=200 duration_ms=12.4 client.address=192.0.2.1 tenant=acme
```

El nivel tiene significado, así que las alertas pueden basarse en él:

| Condición | Nivel |
|---|---|
| Respuesta normal | `info` |
| Estado >= 400 | `warn` |
| Más lento que `slow_threshold_ms` (1000 por defecto) | `warn`, mensaje `slow request` |

Ajustes:

```rust,ignore
AccessLogLayer::default()
    .errors_only()               // omitir 2xx/3xx por completo
    .slow_threshold_ms(250)      // qué cuenta como lento
    .without_ip()                // omitir la IP del cliente
    .use_real_ip(true)           // TrustedRealIp de RealIpLayer, nunca cabeceras crudas
    .skip_paths(["/health", "/ready"]) // sin línea para sondas; segmentos completos
```

`RealIpLayer` debe ejecutarse antes del access log. Con `server::Builder`,
páselo a `.real_ip(layer)`; una capa en el router de la API llega tarde.

Los parámetros de consulta que llevan credenciales se enmascaran con
`[redacted]` antes de escribir la línea. Una clave se enmascara cuando
contiene una palabra secreta, comparada palabra a palabra, así que `api_key`,
`reset_token` y `X-Api-Key` cuentan. Las palabras incluyen `password`, `pass`,
`pwd`, `token`, `jwt`, `secret`, `key`, `signature`, `auth`, `credential`,
`cookie`, `session`, `otp`, más los nombres OAuth `code`, `state` y
`assertion`. Amplía con `.redact_additional("ref")`, o sustituye la lista
entera con `.redact(vec![...])`; las palabras de credenciales (`password`,
`token`, `secret`, `api_key`, ...), `signature` y `code` siguen enmascaradas en todo caso,
también dentro de una clave unida (`secretary` contiene `secret`); una lista propia no lo deshace. El `url.query` del span de la petición se
enmascara igual. Esto cubre **solo las cadenas de consulta**;
para el resto, ver
[security.md](security.md#mantener-los-secretos-fuera-de-tus-registros).

### Enmascarar más parámetros de consulta desde los ajustes

¿Tu app pasa `?ref=abc` y quieres ocultarlo también? Añade el nombre a `[audit]` en vez de cambiar código:

```toml
[audit]
redact_query_params = ["ref", "invite"]
```

Estos nombres se suman a la lista incorporada, nunca la reemplazan. Pasa los ajustes cargados a la capa con `AccessLogLayer::default().with_audit_settings(&settings.audit)`. El `url.query` del span de la petición usa la misma lista.

## ¿De qué inquilino era?

`tenant` nombra al inquilino al que se resolvió la petición, y es `-` cuando no
se resolvió ninguno — una petición al dominio apex o a la consola de operador, o
una aplicación de un solo inquilino. Nunca queda en blanco, de modo que «sin
inquilino» se lee distinto de un campo que se perdió.

No hay nada que cablear: `ChainResolver` publica la identidad cuando resuelve
una, y el log de acceso la lee de vuelta. El mecanismo es
[`rustango::middleware::tenant_log`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/src/middleware/tenant_log.rs),
una ranura por petición que existe porque la identidad del inquilino vive en un
extractor — dentro del handler, por debajo del middleware que necesita
registrarla.

El slug lo elige el operador y a menudo es el nombre del cliente. Cuando los
logs salen de tu infraestructura, etiqueta por id:

```rust,ignore
use rustango::middleware::access_log::{AccessLogLayer, TenantField};

AccessLogLayer::default().tenant_field(TenantField::Id)     // tenant=42
AccessLogLayer::default().tenant_field(TenantField::Both)   // tenant=acme#42
AccessLogLayer::default().tenant_field(TenantField::Off)    // tenant=-
```

> **Solo el camino de la petición.** Un trabajo en segundo plano corre fuera de
> la petición que lo encoló y no tiene inquilino que registrar — la ranura es
> por tarea, y `tokio::spawn` no la hereda. Es una carencia conocida.

## Spans de petición y OpenTelemetry

`TracingLayer` envuelve cada petición en un span siguiendo las
[convenciones semánticas de OpenTelemetry v1.30](https://opentelemetry.io/docs/specs/semconv/http/http-spans/),
de modo que un colector no necesita reglas de renombrado de atributos:

```rust,ignore
use rustango::middleware::tracing_layer::TracingLayer;
use tower::ServiceBuilder;

let app = ServiceBuilder::new().layer(TracingLayer::new()).service(router);
```

El span lleva `http.request.method`, `url.path`, `url.query`,
`network.protocol.version`, `user_agent.original`,
`http.response.status_code`, `http.response.body.size`, `duration_ms`, y
`tenant` / `org_id` en cuanto se resuelve un inquilino. Cuando la petición llega
con una cabecera `traceparent` de W3C, también se registran `trace_id`,
`parent_span_id` y `trace_flags`, que es lo que una capa
`tracing-opentelemetry` recoge para unirse a la traza.

El estado, el tamaño del cuerpo y la duración se registran cuando vuelve la
respuesta, cuando los eventos de la petición ya están escritos. El subscriber
`fmt` solo imprime los campos del span en los eventos, así que nunca muestra
esos tres. Léelos en la línea del access log, o en una capa de OpenTelemetry,
que lee el span al cerrarse.

Merece la pena instalar esta capa aunque solo sea por el campo de inquilino:
como los campos están en el *span*, cada evento emitido durante la petición —
incluidos los del ORM — los lleva en su contexto de span, sin que ningún
subsistema sepa qué es un inquilino.

**`Cli` la instala por ti**, en cada camino de servicio, junto con el access
log.

`[logging] access_log = false` desactiva **solo el access log**. El span de
petición y la cabecera `X-Request-Id` siguen montados. Ese ajuste nombra el log,
y el servicio para el que existe — uno que registra las peticiones en el borde —
es precisamente el que sigue queriendo contexto de traza y correlación de
peticiones.

`server::Builder` también las monta cuando `Cli` le pasa la configuración, cosa
que hace en los caminos de servicio de tenancy — el admin del inquilino y la
consola de operador están tras un despacho por Host que el router de la api
nunca ve, así que las capas van en el router más externo y no en el que tú
pasas. Un `server::Builder` construido totalmente a mano no monta ninguna de
las capas que añade `Cli`: llama a `.observability(..)` para el span y el access
log, y a `.security_headers(..)`, `.allowed_hosts(..)` y `.ssl_redirect(..)`
para las capas de `[security]` — cada una está desactivada hasta que lo hagas.

## Logging en los tests

Los instaladores usan `try_init`, así que llamar a `logging::setup()` desde un
test es seguro aunque otro test ya haya instalado uno. Para hacer aserciones
sobre la salida, prefiere un subscriber acotado a uno global:

```rust,ignore
let subscriber = tracing_subscriber::fmt()
    .with_writer(make_writer)
    .with_max_level(tracing::Level::INFO)
    .finish();
let _guard = tracing::subscriber::set_default(subscriber);
```

`set_default` es local al hilo y devuelve un guard que restaura el subscriber
anterior, de modo que los tests en paralelo no se estorban. `#[tokio::test]`
corre un runtime de hilo actual, lo que mantiene todo el future en el hilo que
cubre el guard.

## No sale nada

- **`RUST_LOG` definida y aun así silencio.** El filtro se lee una vez, al
  instalar. Definir la variable después de `setup()` no cambia nada.
- **Tu propio crate calla en `info`.** `RUST_LOG=info` aplica a todos los
  targets; si pusiste `RUST_LOG=rustango=info`, filtraste fuera tu código.
  Nombra ambos: `RUST_LOG=info,rustango=warn`.
- **Un filtro sobre `crate::something` no casa nada.** Los targets son cadenas; ver
  la nota en [Targets](#targets-nombrar-el-subsistema).
- **Fichero vacío tras un fallo.** El guard de `install()` se destruyó, o el
  proceso murió antes de que el appender volcara. Ver
  [Escribir a un fichero](#escribir-a-un-fichero).
- **Dos subscribers, el segundo ignorado.** `try_init` significa que gana el
  primero. Si llamas a `logging::setup()` *y* a `Cli::with_logging()`, pierde el
  de los ajustes. `install()` avisa cuando ocurre — busca
  `logging setup ignored` en stderr. Con `#[rustango::main]`, añade
  `logging = false`.
