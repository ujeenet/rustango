# Trabajos en segundo plano

Cierto trabajo no debería suceder durante una petición — enviar un correo de
bienvenida, redimensionar una subida, sincronizar una API de terceros. Hacerlo en
línea hace esperar al usuario y acopla la respuesta a una llamada externa poco
fiable. Un **trabajo en segundo plano** mueve ese trabajo a una cola: el handler
retorna de inmediato, y un pool de workers ejecuta el trabajo momentos después,
con **reintentos automáticos** y una ruta **dead-letter** para los fallos — una
cola de tareas, íntegramente en Rust.

[![Background jobs in Rustango: a handler dispatches a Job onto a queue, worker tasks run it, retryable failures back off and retry, fatal ones go to a dead-letter handler](../img/jobs.png)](../img/jobs.png)

> **¿Un término nuevo aquí?** *cola*, *worker*, *reintento/backoff*,
> *dead-letter* — ver el [glosario](glossary.md).

> **Fuente:** `rustango::jobs` (`Job`, `JobQueue`, `InMemoryJobQueue`,
> `JobError`, `JobDeadLetter`) y `rustango::jobs::DatabaseJobQueue` (la cola
> respaldada por tabla, alias de `pg::PgJobQueue`) — tras la feature `jobs`;
> `DatabaseJobQueue` y `make:worker` necesitan además `jobs-postgres` (ambas
> en `batteries`, no en el conjunto por defecto).
>
> **Versión ejecutable:** los fragmentos in-memory, de reintento y de
> dead-letter están copiados de
> [`jobs_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/jobs_doc.rs)
> (`cargo test -p rustango --test jobs_doc`); la cola persistente se prueba con
> dogfooding sobre SQLite mediante
> [`jobs_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/jobs_sqlite_live.rs)
> (`cargo test -p rustango --features sqlite,jobs-postgres --test jobs_sqlite_live`).

## Tabla de contenidos

- [Paso 1 — Definir un trabajo](#paso-1--definir-un-trabajo)
- [Paso 2 — Iniciar una cola](#paso-2--iniciar-una-cola)
- [Paso 3 — Despachar desde un handler](#paso-3--despachar-desde-un-handler)
- [Paso 4 — Cablearlo en tu aplicación](#paso-4--cablearlo-en-tu-aplicación) — el ejemplo completo
- [Trabajos retrasados, cancelables y únicos](#trabajos-retrasados-cancelables-y-únicos)
- [Ejecutar los workers (CLI + producción)](#ejecutar-los-workers-cli--producción)
- [Reintentos y backoff](#reintentos-y-backoff)
- [El contexto del trabajo: id, intento, parada](#el-contexto-del-trabajo-id-intento-parada)
- [El handler dead-letter](#el-handler-dead-letter)
- [Historial de ejecuciones](#historial-de-ejecuciones)
- [La página Jobs en el admin](#la-página-jobs-en-el-admin)
- [La cola persistente (producción)](#la-cola-persistente-producción)
- [¿Quién inició este job?](#quién-inició-este-job)
- [Trabajos con multi-tenancy](#trabajos-con-multi-tenancy)
- [Barridos programados con multi-tenancy](#barridos-programados-con-multi-tenancy)
- [Apagado del scheduler](#apagado-del-scheduler)
- [Referencia](#referencia)
- [Véase también](#véase-también)

---

## Paso 1 — Definir un trabajo

Un trabajo es una struct serializable que implementa `Job`. El payload es lo que
se encola (serializado a JSON); `run()` es el trabajo. `NAME` enruta un payload
encolado de vuelta a su handler, así que debe ser único.

Genera un esqueleto con la CLI — `cargo run -- make:job WelcomeEmail` escribe
`src/welcome_email.rs`; añade `pub mod welcome_email;` a `src/lib.rs` — o
escríbelo a mano:

```rust
// src/welcome_email.rs
use rustango::jobs::{Job, JobError};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct WelcomeEmail {
    pub to: String,
}

impl Job for WelcomeEmail {
    const NAME: &'static str = "welcome_email";

    async fn run(&self) -> Result<(), JobError> {
        tracing::info!(to = %self.to, "welcome email job ran");
        Ok(())
    }
}
```

`run()` recibe solo el payload: ni pool de base de datos ni mailer. Así que pon en
el payload lo que el trabajo necesita, como la dirección.
El [Paso 4](#paso-4--cablearlo-en-tu-aplicación) le da al trabajo un mailer para
que pueda enviar de verdad.

`run()` retorna:

- `Ok(())` — hecho.
- `Err(JobError::Retryable(msg))` — transitorio; el worker reintenta con backoff.
- `Err(JobError::Fatal(msg))` — permanente; omite reintentos, dead-letter
  inmediato.

Sobrescribe `const MAX_ATTEMPTS: u32 = 3;` en la impl para cambiar el tope de
**intentos totales** — no de reintentos. El valor por defecto de 5 es una
ejecución inicial más cuatro reintentos; `MAX_ATTEMPTS = 3` da dos reintentos.
`0` cuenta como `1`: el trabajo se ejecuta una vez.

Un handler que necesita estado que el payload no puede llevar, como un mailer,
se registra con `queue.register_with(move |job: WelcomeEmail, _ctx| async move { … })`.
Esa closure se ejecuta en lugar de `Job::run` y puede guardar valores que muevas a
ella. Ambas colas incluidas lo admiten. El Paso 4 muestra uno completo.

`Job` y `JobQueue` usan `async fn` nativo: escribe `async fn run(&self)` como arriba, sin `#[async_trait]` ni la dependencia `async-trait`. Solo un trait que usas como `dyn`, como un backend de autenticación, sigue necesitando `#[async_trait]`.

---

## Paso 2 — Iniciar una cola

Para un único proceso (y para dev y tests), `InMemoryJobQueue` ejecuta los
trabajos en tareas worker de tokio — sin base de datos. **Registra cada tipo de
trabajo, luego `start()` los workers** (los trabajos no se recogen hasta que lo
hagas):

```rust
use rustango::jobs::{InMemoryJobQueue, JobQueue, JobRegistry};
use std::sync::Arc;

let queue = Arc::new(InMemoryJobQueue::with_workers(4));   // 4 worker tasks
queue.register::<WelcomeEmail>().await;                    // before start/dispatch
queue.start().await;

// ... app runs ...

queue.shutdown().await;   // on shutdown: drain in-flight jobs, then stop
```

`shutdown()` da a los trabajos en curso un periodo de gracia (`shutdown_grace`,
5 s por defecto), y luego los aborta y los vuelve a encolar. Los trabajos en cola
y los reintentos aparcados siguen en cola, y un nuevo `start()` los recoge.

Los trabajos son **at-least-once**. Un trabajo en curso ve la parada con
[`JobCtx::stopping`](#el-contexto-del-trabajo-id-intento-parada), y un trabajo
abortado vuelve a ejecutarse desde el principio (la cola en BD
libera su fila aunque el trabajo acabara de terminar). El aborto gasta un intento.
Haz que cada trabajo sea idempotente.

Mantén el `Arc<InMemoryJobQueue>` en el estado de tu aplicación para que los
handlers puedan alcanzarlo.

> **In-memory significa in-memory.** Los trabajos encolados o en curso se
> **pierden al reiniciar**. Para todo lo que no puedas permitirte perder, usa la
> [cola persistente](#la-cola-persistente-producción).

---

## Paso 3 — Despachar desde un handler

Una vez la cola está en marcha, despachar es una sola llamada — encola y retorna
de inmediato, así que la petición no espera al trabajo:

```rust
queue.dispatch(&WelcomeEmail { to: "ada@example.com".into() }).await?;
```

Un worker lo recoge y ejecuta `run()` momentos después. Verificado de extremo a
extremo: los tres trabajos despachados se ejecutan todos en los workers.

```rust
for to in ["a@example.com", "b@example.com", "c@example.com"] {
    queue.dispatch(&WelcomeEmail { to: to.into() }).await.unwrap();
}
// → all three WelcomeEmail::run() calls execute on the worker pool
```

---

## Trabajos retrasados, cancelables y únicos

`dispatch_at` encola un trabajo para ejecutarlo más tarde y devuelve su
`JobId`. Guarda el id (`id.to_string()`), y `cancel` descarta el trabajo hasta
que un worker lo inicia:

```rust
use rustango::jobs::{Dispatch, JobId, JobSink, UniqueKey};

let when = chrono::Utc::now() + chrono::Duration::days(7);
let id = queue.dispatch_at(&DeleteAccount { user_id: 42 }, when).await?;
account.deletion_job = Some(id.to_string());

// Later, maybe from another process:
let id: JobId = stored.parse()?;
let dropped = queue.cancel(&id).await?;   // false once the job runs or ran
```

`enqueue` acepta todas las opciones. Una `UniqueKey` mantiene un solo trabajo de
un tipo con esa clave en cola o en ejecución; un segundo despacho devuelve
`Enqueued::Duplicate` con el id del primer trabajo y no encola nada:

```rust
let key = UniqueKey::new(format!("delete-account:{}", user.id))?;
let queued = queue
    .enqueue(&DeleteAccount { user_id: user.id }, Dispatch::at(when).unique(key))
    .await?;
let id = queued.id();   // the new job, or the one already queued
```

- `cancel` también descarta un trabajo que espera un reintento. Nunca detiene un
  trabajo en ejecución.
- Una clave tiene de 1 a 200 caracteres, sin espacios al principio ni al final,
  y se compara exactamente (distingue mayúsculas) en todos los backends. Queda
  libre de nuevo cuando su trabajo termina, pasa a dead-letter o se cancela.
- En la cola de base de datos, una clave necesita la columna `unique_key`, que
  añade `ensure_table`; hasta entonces un despacho único se rechaza.
- En un bloque `atomic`, ambas colas retienen la clave desde el `enqueue`: un
  segundo `enqueue` en el bloque devuelve `Duplicate`, y un rollback la libera.


---

## Paso 4 — Cablearlo en tu aplicación

Juntando los pasos 1–3 para la aplicación de [Primeros pasos](getting-started.md):
dale al trabajo un mailer, regístralo **una sola vez en el arranque**, inicia los
workers, entrega la cola a una ruta y drena al apagar.

Primero el archivo del trabajo. Conserva el trabajo `WelcomeEmail` del Paso 1 y
añade dos cosas: una función `register` y una ruta `/signup`.

```rust
// src/welcome_email.rs
use std::sync::Arc;

use axum::{http::StatusCode, routing::post, Extension, Json, Router};
use rustango::email::{BoxedMailer, Email};
use rustango::jobs::{InMemoryJobQueue, Job, JobError, JobRegistry, JobSink};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct WelcomeEmail {
    pub to: String,
}

impl Job for WelcomeEmail {
    const NAME: &'static str = "welcome_email";

    // Not called here: `register` below gives the queue a handler instead.
    async fn run(&self) -> Result<(), JobError> {
        tracing::info!(to = %self.to, "welcome email job ran");
        Ok(())
    }
}

/// Register the job with a handler that holds the mailer. Call it once at
/// boot, before `start()`.
pub async fn register<Q: JobRegistry>(queue: &Q, mailer: BoxedMailer) {
    queue
        .register_with(move |job: WelcomeEmail, _ctx| {
            // The closure runs once per job, so each run takes its own copy.
            let mailer = mailer.clone();
            async move {
                Email::new()
                    .to(job.to)
                    .subject("Welcome")
                    .body("Thanks for signing up.")
                    .send(&*mailer)
                    .await
                    .map_err(|e| {
                        if e.is_retryable() {
                            JobError::Retryable(e.to_string()) // mail server down
                        } else {
                            JobError::Fatal(e.to_string()) // bad address: no retry
                        }
                    })
            }
        })
        .await;
}

#[derive(Deserialize)]
pub struct Signup {
    pub email: String,
}

async fn signup(
    Extension(queue): Extension<Arc<InMemoryJobQueue>>,
    Json(form): Json<Signup>,
) -> StatusCode {
    // ... create the user here ...
    // `dispatch` returns at once; a worker sends the email.
    match queue.dispatch(&WelcomeEmail { to: form.email }).await {
        Ok(()) => StatusCode::CREATED,
        Err(e) => {
            tracing::error!(error = %e, "could not queue the welcome email");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

pub fn router(queue: Arc<InMemoryJobQueue>) -> Router {
    Router::new()
        .route("/signup", post(signup))
        .layer(Extension(queue))
}
```

`mailer` es un `Arc`, así que `&*mailer` pasa el mailer que lleva dentro.

Luego `src/main.rs`. Es el archivo generado de Primeros pasos, con la cola
añadida. El scaffolder pone el cuerpo en `run()`; las líneas van ahí. Las líneas
marcadas con `NEW` son las nuevas — conserva las líneas del admin y de los ajustes:

```rust
// src/main.rs: keep the scaffolded main(), which calls run()
use std::sync::Arc;

use myblog::urls;
use rustango::jobs::{InMemoryJobQueue, JobQueue}; // NEW

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    let loaded = rustango::config::Settings::load_from_env();
    let settings = loaded.as_ref().cloned().unwrap_or_default();
    let admin_settings = settings.clone();

    // NEW 1. The mailer, from the [mail] settings (see the email guide).
    let mailer = rustango::email::from_settings(&settings.mail)?;

    // NEW 2. Build the queue and register every job type BEFORE start().
    let queue = Arc::new(InMemoryJobQueue::with_workers(4));
    myblog::welcome_email::register(&*queue, mailer).await;
    queue
        .on_dead_letter(|dl| async move {
            tracing::error!(job = dl.name, attempts = dl.attempts, error = %dl.error,
                            "job dead-lettered");
        })
        .await;

    // NEW 3. Start the workers — tokio tasks that run inside THIS process.
    queue.start().await;
    let draining = Arc::clone(&queue);

    rustango::manage::Cli::new()
        // NEW 4. Mount the /signup route, which holds the queue.
        .api(urls::api().merge(myblog::welcome_email::router(queue)))
        .try_nest_with(urls::admin_prefix(&settings), move |pool| {
            urls::admin_router(pool, &admin_settings)
        })
        .with_health()
        .with_loaded_settings(loaded)
        // NEW 5. Drain the queue after the server stops (SIGINT and SIGTERM).
        .on_shutdown(move || async move { draining.shutdown().await })
        .run()
        .await
}
```

Pruébalo con `cargo run` y, en otra terminal:

```bash
curl -X POST http://localhost:8080/signup \
     -H "content-type: application/json" \
     -d '{"email":"ada@example.com"}'
```

La petición responde `201` al momento. Con el backend de correo por defecto (la
consola), el correo aparece en la terminal del servidor un instante después.

Para enviar un `Email` que construyes en el handler no necesitas tu propio tipo de
trabajo: `rustango::email::jobs::register_email_job` y `dispatch_email` lo hacen en
dos llamadas. Mira
[Envíalo fuera de la petición](email.md#envíalo-fuera-de-la-petición).

> **Pon el drenaje en `on_shutdown`, no después de `run()`.** Las versiones
> anteriores de este ejemplo llamaban a `queue.shutdown()` en la línea *posterior* a `run()`, y esa línea
> no podía ejecutarse nunca: nada manejaba SIGTERM, así que la parada del
> orquestador mataba el proceso de inmediato. Ahora `run()` retorna con la
> señal — pero `on_shutdown` sigue siendo el lugar correcto, porque también se
> ejecuta en la ruta de tenancy y se ordena bien respecto al drenaje del
> servidor.

> **Almacena el tipo de cola concreto.** El trait `JobQueue` **no es
> object-safe** (sus `register`/`dispatch` son genéricos), así que no puedes
> mantener `Arc<dyn JobQueue>` en el estado — conserva el `Arc<InMemoryJobQueue>`
> concreto (o `Arc<DatabaseJobQueue>`).

### Un trabajo que lee la base de datos

`Cli::jobs` construye la cola cuando `runserver` ya ha migrado la base de datos,
así que un trabajo puede guardar el pool del servidor. El builder recibe un
`JobsInit`: el pool, el único mailer de la app (`Cli::mailer`, si no
`[mail] backend`), los ajustes y el tier. `Cli` arranca la cola, se la da a los
handlers como `Extension<Arc<DatabaseJobQueue>>` y llama a su `shutdown()` tras
el drenaje, antes de `on_shutdown`:

```rust
// src/main.rs
use myblog::blog::models::Post;
use myblog::welcome_email::WelcomeEmail;
use rustango::email::Email;
use rustango::jobs::{DatabaseJobQueue, JobError, JobRegistry, JobsInitError};
use rustango::sql::FetcherPool;

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::manage::Cli::new()
        .with_settings_from_env() // [mail] backend builds the app's one mailer
        // Runs once the database is migrated, with the server's pool.
        .jobs(|init| async move {
            DatabaseJobQueue::ensure_table(init.pool()).await?;
            let queue = DatabaseJobQueue::with_workers(init.pool().clone(), 4);
            let pool = init.pool().clone();
            let mailer = init.mailer().cloned()
                .ok_or_else(|| JobsInitError::other("set [mail] backend"))?;
            queue
                .register_with(move |job: WelcomeEmail, _ctx| {
                    let (pool, mailer) = (pool.clone(), mailer.clone());
                    async move {
                        let posts = Post::objects()
                            .fetch(&pool)
                            .await
                            .map_err(|e| JobError::Retryable(e.to_string()))?;
                        Email::new()
                            .to(job.to)
                            .subject("Welcome")
                            .body(format!("There are {} posts waiting for you.", posts.len()))
                            .send(&*mailer)
                            .await
                            .map_err(|e| JobError::Retryable(e.to_string()))
                    }
                })
                .await;
            Ok(queue)
        })
        .run()
        .await
}
```
`Cli::jobs` es para una app de una sola base: con `Cli::tenancy()` se rechaza
(`JobsUnderTenancy`), porque su tabla de trabajos estaría en el registro, donde
los workers nunca escriben. Para trabajo en la base de cada tenant usa
[`Cli::tenant_jobs`](#trabajos-con-multi-tenancy). En el tier prod un mailer
`console` o `memory` detiene el arranque.

---

## Ejecutar los workers (CLI + producción)

`start()` lanza los workers como **tareas de tokio dentro del proceso actual**.
Así que cuando arrancas tu aplicación con la CLI — `cargo run` (que ejecuta el
servidor) — los workers corren justo a su lado. Para la mayoría de las
aplicaciones eso es todo lo que necesitas: **un proceso sirve peticiones *y*
drena la cola**; no hay un comando worker aparte.

```bash
cargo run                 # starts the server AND the in-process workers
cargo run -- make:job WelcomeEmail   # scaffold a new job type
```

### `run-workers`, el mismo binario sin HTTP

Un binario que registra su cola con `Cli::jobs` (o `Cli::tenant_jobs` con
`Cli::tenancy()`) y, sin tenancy, su planificador con `Cli::scheduler` puede
ejecutar solo eso:

```bash
cargo run -- run-workers
```

Nunca migra: espera a que la base (con tenancy, el registro
y cada tenant) tenga cada migración de este binario, luego arranca la cola y el
planificador, sin abrir ningún puerto salvo que pidas [sondas](#sondas-para-run-workers). Necesita un proyecto con motor v2; con el
motor v1, o para no esperar, fija `[migrate] boot = "off"`.
`[migrate] database_url` se usa para la espera como en el arranque. Los hooks `seed` y
`before_serve` no se ejecutan. Registra `workers running` cada minuto en
`rustango::workers`. No escribe nada en el registro: las comprobaciones de
arranque que ejecuta solo leen.

Con SIGTERM detiene el planificador, luego la cola o las colas (los trabajos en
curso terminan dentro del plazo de apagado de la cola), y luego ejecuta
`on_shutdown`. Sin cola ni planificador registrados, sale con un error.
`runserver` también arranca el planificador salvo que reciba `--no-scheduler`;
dale la opción a los pods web cuando los workers corren en otro sitio:

```rust
Cli::new()
    .jobs(|init| async move { /* construir la cola */ })
    .scheduler(|init| {
        let s = Scheduler::new();
        s.every("sweep", Duration::from_secs(300), || async { /* .. */ });
        s
    })
```

`Cli::scheduler` se rechaza con `Cli::tenancy()` (`SchedulerUnderTenancy`): su
pool sería el del registro. El `every` del planificador cuenta desde el arranque
de cada proceso, así que ejecuta un solo pod `run-workers` para él, o protege la
tarea con `once_per_period`. Con tenancy, arranca tu propio bucle en
[`Cli::tenant_tasks`](tenancy.md#pools-de-tenants-en-una-tarea-en-segundo-plano),
que recibe el pool de cada tenant.

#### Sondas para `run-workers`

Una *sonda* es una pequeña pregunta HTTP que Kubernetes hace a tu pod una y otra
vez: «¿estás vivo?» y «¿estás listo?». Un worker no tiene servidor web, así que por
defecto nadie responde. Dale una dirección y responde a esas dos preguntas, y a
nada más:

```bash
cargo run -- run-workers --probe-addr 0.0.0.0:8081
curl -i http://127.0.0.1:8081/ready
```

```yaml
livenessProbe:
  httpGet: { path: /health, port: 8081 }
  periodSeconds: 10
readinessProbe:
  httpGet: { path: /ready, port: 8081 }
  periodSeconds: 5
```

| Ruta | Respuesta |
|---|---|
| `/health` | 200 en cuanto arranca el proceso, también durante una larga espera de migraciones. 503 cuando el bucle principal de `run-workers`, o con tenancy el bucle que reparte los jobs de los tenants, lleva 30 segundos sin moverse. Entonces Kubernetes reinicia el pod. |
| `/ready` | 503 mientras espera las migraciones y mientras se detiene. 200 cuando los workers funcionan y la base de datos responde (con tenancy: el registro). |

`/health` vigila el proceso, no tus trabajos: un trabajo lento no lo hace fallar, y
una base de datos caída tampoco. Un reinicio no arreglaría eso.

La dirección viene de `--probe-addr`, luego de la variable `RUSTANGO_PROBE_ADDR`,
luego de `probe_addr` en `[workers]` del archivo de ajustes. Si el puerto está
ocupado, el proceso se detiene al momento y lo dice. Las respuestas solo llevan un
estado, sin nombres ni errores. Aun así, deja ese puerto dentro de tu clúster.

### Un proceso worker dedicado (producción)

A escala, a menudo quieres los workers **separados** del nivel web — para que un
pico de tráfico no pueda dejar sin recursos a los trabajos, y para escalar cada
uno de forma independiente. Con la [cola
persistente](#la-cola-persistente-producción) cada proceso extrae de la misma
tabla `rustango_jobs`, así que simplemente ejecuta un segundo binario, sin
servidor, que construye la cola, la inicia y bloquea hasta una señal.
`cargo run -- make:worker Worker` escribe un esqueleto. Aquí el worker abre su
propio pool, así que su closure de `register_with` puede guardar el pool y el
mailer. El trabajo lee el modelo `Post` de Primeros pasos:

```rust
// src/bin/worker.rs — run with `cargo run --bin worker`
use std::sync::Arc;

use myblog::blog::models::Post;
use myblog::welcome_email::WelcomeEmail;
use rustango::email::Email;
use rustango::jobs::{DatabaseJobQueue, JobError, JobQueue, JobRegistry};
use rustango::sql::{FetcherPool, Pool};

#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A worker never runs main.rs, so it loads `.env` and the settings itself.
    rustango::env::load_dotenv();
    let settings = rustango::config::Settings::load_from_env()?;
    let mailer = rustango::email::from_settings(&settings.mail)?;
    let pool = Pool::connect_from_env().await?; // DB_* or DATABASE_URL
    DatabaseJobQueue::ensure_table(&pool).await?;

    let queue = Arc::new(DatabaseJobQueue::with_workers(pool.clone(), 8));
    // Register the SAME job types the web process dispatches.
    queue
        .register_with(move |job: WelcomeEmail, _ctx| {
            let pool = pool.clone();
            let mailer = mailer.clone();
            async move {
                let posts = Post::objects()
                    .fetch(&pool)
                    .await
                    .map_err(|e| JobError::Retryable(e.to_string()))?;
                Email::new()
                    .to(job.to)
                    .subject("Welcome")
                    .body(format!("There are {} posts waiting for you.", posts.len()))
                    .send(&*mailer)
                    .await
                    .map_err(|e| JobError::Retryable(e.to_string()))
            }
        })
        .await;
    queue.start().await;

    // Blocks until Ctrl-C (SIGINT) *or* SIGTERM. `tokio::signal::ctrl_c()`
    // alone is SIGINT-only on Unix, so a worker waiting on it is killed
    // outright by `docker stop` / a pod eviction and drains nothing.
    rustango::server::shutdown::shutdown_signal().await;
    queue.shutdown().await;                     // drain in-flight, then exit
    Ok(())
}
```

Despliégalo como su propio contenedor/servicio y escálalo a **N réplicas** —
todas extraen de la tabla compartida de forma segura. El proceso web entonces
solo necesita `dispatch`, pero debe `register` cada tipo de job que despacha (sin `start()`), o construir su cola con `.allow_unregistered_dispatch()`; un dispatch no registrado se rechaza. Una cola iniciada libera por sí misma las filas de un worker caído (véase
[Recuperar workers caídos](#la-cola-persistente-producción)).

Dos colas distintas sobre una tabla (por ejemplo, un mailer y un generador de
informes con sus propios handlers) se quitan los trabajos entre sí. Da a cada una
su nombre con `.queue_name("mailer")` en el lado que despacha y en el que
trabaja: una cola con nombre solo ejecuta sus trabajos, y una sin nombre solo los
trabajos sin nombre. Los workers anteriores a `queue_name` lo ignoran y ejecutan
también los trabajos con nombre: detenlos antes de despachar en una cola con
nombre.

---

## Reintentos y backoff

Un trabajo que retorna `Retryable` se reencola con **backoff exponencial** (1s,
2s, 4s, 8s, …, con tope en 1024s) hasta agotar `MAX_ATTEMPTS` intentos totales.
Úsalo para fallos transitorios — un timeout, una API con límite de tasa, un
deadlock:

```rust
impl Job for FlakyImport {
    const NAME: &'static str = "flaky_import";
    async fn run(&self) -> Result<(), JobError> {
        match call_external_api().await {
            Ok(_)  => Ok(()),
            Err(e) => Err(JobError::Retryable(e.to_string())),   // try again later
        }
    }
}
```

El test que lo respalda despacha un trabajo que falla una vez y luego tiene
éxito, y afirma que **se ejecutó más de una vez y finalmente tuvo éxito** — el
reintento realmente ocurre.

Para cambiar la espera de todos los trabajos de un tipo, sobrescribe
`fn retry_backoff(failed_attempt: u32) -> Duration` en el impl (`failed_attempt` vale
0 tras la primera ejecución). Para fijar el límite o la espera a partir del payload,
sobrescribe `fn max_attempts(&self) -> u32` o
`fn retry_delay(&self, failed_attempt: u32) -> Duration`; por defecto devuelven
`MAX_ATTEMPTS` y `retry_backoff`. El límite se lee al despachar.
`jobs::exponential_backoff(base, failed_attempt)` es la curva por defecto con tu
propia base: `base`, doblada por cada fallo, con tope en `base · 1024`.

---

## El contexto del trabajo: id, intento, parada

Ambas colas llaman a `Job::run_with(&self, ctx: &JobCtx)`. Por defecto llama a
`run()`, así que los trabajos que solo implementan `run` funcionan sin cambios.
Sobrescríbelo para leer:

- `ctx.id()` — el id del trabajo, el mismo en cada reintento. Único solo en su cola.
- `ctx.idempotency_key(scope)` — el id bajo tu ámbito, para un sistema externo.
- `ctx.attempt()` — 1 en la primera ejecución, 2 en el primer reintento.
- `ctx.stopping()` / `ctx.is_stopping()` — la cola se está deteniendo; termina
  dentro de `shutdown_grace` o la ejecución se aborta y vuelve a la cola. En la
  cola de base de datos también se disparan cuando la ejecución perdió su lease
  (`ctx.lease_lost()`): otro worker tomó la fila, así que para pronto, porque el
  resultado de esta ejecución se descarta.

Usa `idempotency_key` como la clave que ve un sistema externo, para que un cobro
reintentado no se cobre dos veces. El id de la cola en BD es el id de la fila más
su momento de encolado, así que una tabla recreada no lo repite. Los tenants con
su propia tabla de trabajos empiezan igualmente en la fila 1; pasa un ámbito que
distinga las tablas, como el slug del tenant:

```rust
use rustango::jobs::{Job, JobCtx, JobError};

impl Job for ChargeCard {
    const NAME: &'static str = "charge_card";

    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("ChargeCard runs through run_with".into()))
    }

    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        let key = ctx.idempotency_key(&self.tenant);   // la misma clave en cada reintento
        stripe_charge(self.order_id, self.cents, &key)
            .await
            .map_err(|e| JobError::Retryable(e.to_string()))
    }
}
```

Un handler pasado a `register_with` recibe el payload y el `JobCtx`:
`register_with(|job: T, ctx: JobCtx| async move { … })`.

### Un trabajo que inicia otro trabajo

A veces un trabajo termina y debe empezar otro, como un corredor que entrega el
testigo. El segundo es un *trabajo siguiente*. Ponlo en la cola con `ctx.enqueue`:

```rust
use rustango::jobs::{Dispatch, JobCtx, JobRegistry as _};
use std::time::Duration;

queue
    .register_with(|order: PayOrder, ctx: JobCtx| async move {
        // ... take the payment, then:
        let receipt = SendReceipt { order_id: order.order_id };
        ctx.enqueue(&receipt, Dispatch::after(Duration::from_secs(60))).await?;
        Ok(())
    })
    .await;
queue.register::<SendReceipt>().await; // the follow-up needs a handler too
```

- El trabajo siguiente va a la cola de la que vino este trabajo. En el worker de un
  tenant va al mismo tenant. No necesitas llevar la cola contigo.
- Funciona en todas las colas incluidas. Un tipo de trabajo sin handler en esa cola
  se rechaza con un error.
- `ctx.pool()` es la base de datos de esta cola (en el worker de un tenant, la del
  tenant). Es un `Option`: la cola en memoria no tiene base de datos, así que allí
  es `None`.
- Dentro de un bloque `atomic` sobre `ctx.pool()` (una transacción: se guarda todo o
  nada) el trabajo siguiente se guarda junto con tus otras escrituras. Ningún worker
  lo ve antes del commit. El bloque necesita su propia copia del contexto, así que
  llama antes a `ctx.clone()`.

---

## El handler dead-letter

Cuando un trabajo agota sus reintentos — o retorna `Fatal` de inmediato — se
entrega al callback **dead-letter** en lugar de desvanecerse. Registra uno (antes
de `start`) para registrar, alertar o persistir el fallo:

```rust
queue
    .on_dead_letter(|dl| async move {
        // dl: JobDeadLetter { name, payload, attempts, error, tenant }
        tracing::error!(job = dl.name, attempts = dl.attempts, error = %dl.error,
                        "job dead-lettered");
    })
    .await;
```

Un error `Fatal` omite los reintentos y aterriza aquí en el primer intento:

```rust
async fn run(&self) -> Result<(), JobError> {
    Err(JobError::Fatal("unprocessable payload".into()))   // → dead-letter now
}
```

El test confirma que el callback se dispara exactamente una vez para un trabajo
`Fatal`, con el `name` y el `error` del trabajo intactos.

En la cola de base de datos, un trabajo muerto pasa primero a `rustango_jobs_failed`
(nombre, payload, intentos, error, contexto, nombre de cola y clave única) y luego se
ejecuta el callback. Un callback que entra en pánico o falta no pierde nada. El callback
se ejecuta como máximo una vez: un fallo entre el traslado y el callback lo omite, así
que trata la tabla, no el callback, como el registro. Borra las filas antiguas según un
calendario:

```rust
DatabaseJobQueue::purge_failed_jobs(&pool, Duration::from_secs(30 * 86_400)).await?;
```

`migrate` crea ambas tablas, como `ensure_table`. Una cola se niega a despachar o ejecutar trabajos
(`JobError::TableMissing`) hasta que existan ambas tablas, así que una migración
escrita a mano también las necesita (tipos de Postgres; MySQL usa `JSON` /
`DATETIME(6)` / `VARCHAR(255)`, SQLite `TEXT`):

```sql
CREATE TABLE rustango_jobs_failed (
    id         BIGSERIAL   PRIMARY KEY,
    job_id     BIGINT      NOT NULL,
    name       TEXT        NOT NULL,
    payload    JSONB       NOT NULL,
    attempts   INTEGER     NOT NULL,
    error      TEXT        NOT NULL,
    context    JSONB,
    queue_name TEXT,
    unique_key TEXT,
    created_at TIMESTAMPTZ,
    failed_at  TIMESTAMPTZ NOT NULL,
    max_attempts INTEGER
);
CREATE INDEX rustango_jobs_failed_at_idx ON rustango_jobs_failed (failed_at);
CREATE INDEX rustango_jobs_failed_job_idx ON rustango_jobs_failed (job_id);
```

---

## Historial de ejecuciones

El historial de ejecuciones (cuándo se ejecutó un trabajo, cuánto tardó, cómo
terminó) solo está descrito en inglés por ahora: [Run history](https://github.com/ujeenet/rustango/blob/main/docs/jobs.md#run-history-when-did-it-run-and-how-long).

---

## La página Jobs en el admin

El admin tiene una página para los trabajos en segundo plano. Abre
`/admin/__jobs` (el prefijo de tu admin, luego `/__jobs`). Un **job** es una
tarea para un worker, por ejemplo «envía este correo». La página muestra los
jobs de la base de datos que usa este admin: la base de la app, o la base
propia del tenant en un admin de tenant.

La página tiene tres pestañas, una por **estado** (dónde está un job ahora):

| Pestaña | Qué significa |
|---|---|
| Dead | Falló para siempre. No vuelve a correr solo. |
| Waiting | El job espera a un worker. Un job que falló y lo intentará otra vez también espera aquí, con su último error. |
| Running | Un worker lo tiene ahora. La etiqueta «out of attempts» dice que no le quedan intentos. |

Dead es la primera pestaña, porque por eso se abre la página. Haz clic en un id
para ver los detalles: tipo, cola, intentos, horas, el worker que lo tiene y el
error completo.

Puedes filtrar por tipo de job y cola. Un filtro debe coincidir exactamente. En
una tabla grande, un filtro mira los 2.000 jobs más nuevos de la pestaña. La
página avisa cuando puede haber más, y «next» sigue.

### Qué puedes hacer

| Botón | Cuándo | Qué pasa |
|---|---|---|
| Retry | Un job muerto | Vuelve a esperar, **con el mismo id**, y toca ya. Recibe sus intentos otra vez: un job con `MAX_ATTEMPTS = 5` recibe 5 ejecuciones más. |
| Cancel | Un job que espera | Se borra y no corre. Un job que ya empezó no se puede cancelar. |
| Delete | Un job muerto, o uno vivo sin intentos que ningún worker esté corriendo | La fila se borra para siempre. |

Retry guarda la cuenta de intentos. Dentro del job, `ctx.attempt()` sigue
subiendo: un job que murió tras 1 ejecución ve `2` en su primer retry. Una
ejecución que un worker perdió puede seguir viva, y un retry no la para. **Haz
los handlers idempotentes**: correr dos veces debe ser seguro. Si tu job
escribe en otro sistema, usa el id del job y el intento como clave de esa
escritura.

Un worker en el mismo proceso empieza el retry enseguida. Un worker en otro
proceso lo ve en su siguiente revisión (para un worker de tenant, hasta
`idle_poll_max`, 5 minutos por defecto).

Algunos retry se rechazan, y la página dice por qué:

- Otro job que espera tiene la misma clave única. La página enlaza ese job.
- La fila muerta es muy vieja y no tiene hora de encolado. Lanza un job nuevo.
- A la tabla de jobs le falta una columna que el job necesita. Corre `migrate` y vuelve a probar.

### Quién puede hacer qué

Cuatro permisos (codenames) protegen la página. Un superusuario los tiene todos.

| Codename | Te deja |
|---|---|
| `rustango_jobs.view` | Ver la página, los errores y los tamaños |
| `rustango_jobs.view_payload` | Ver la entrada de un job (su payload) |
| `rustango_jobs.manage` | Retry y cancel |
| `rustango_jobs.delete` | Delete |

```rust
// Este usuario mira y hace retry, pero no borra.
let admin = rustango::admin::Builder::new(pool)
    .with_user_perms(["rustango_jobs.view".to_owned(), "rustango_jobs.manage".to_owned()])
    .build();
```

Los logins de staff del admin solo pueden tener `view` y `manage`. Un admin de
solo lectura (`.read_only(["rustango_jobs"])` o `.read_only_all()`) muestra la
página sin botones. La lista de tablas del admin (`show_only`) no oculta esta
página: lo hacen los codenames. `migrate` añade los cuatro codenames a cada
tenant.

La ruta `__jobs` es de esta página. Un modelo con la tabla `__jobs` detiene la
construcción del admin con un error claro. Cambia el nombre de esa tabla.

### Lo que la página nunca muestra

- Un payload **sellado** (un job con `PayloadCodec::Sealed`) nunca se abre. La
  página muestra solo «sealed», el id de la clave y el tamaño.
- Un payload normal necesita `view_payload`. Sin él ves solo el tamaño.
- Del contexto del job, solo se muestra «queued by».

Cada acción escribe una entrada en el log de auditoría («Activity»). Guarda el
tipo, la cola, los intentos y los tamaños, más la longitud y un hash del error.
Nunca guarda el texto del error ni el payload: un error puede citar datos
personales, y el log de auditoría vive más tiempo.

### Jobs que deben quedarse

Un tipo de job puede pedir que la página no lo cancele ni lo borre. Retry sigue
funcionando. El crate de schedules lo hace con su job de reloj:

```rust
rustango::inventory::submit! { rustango::jobs::ProtectedJob::new("app:clock") }
```

La página muestra solo la cola en base de datos (`DatabaseJobQueue`,
`TenantJobs`). La cola en memoria vive en un proceso, así que ninguna página
puede mostrarla.

---

## La cola persistente (producción)

`InMemoryJobQueue` es de un solo proceso y olvida al reiniciar. Para despliegues
reales — múltiples workers, múltiples réplicas, trabajos que deben sobrevivir a
una caída — usa **`DatabaseJobQueue`** (el mismo tipo que `PgJobQueue`). Los
trabajos viven en una tabla `rustango_jobs`; los workers reservan una fila dentro
de una transacción (`FOR UPDATE SKIP LOCKED` en PostgreSQL y MySQL, un solo
`UPDATE … RETURNING` en SQLite), así que es seguro entre procesos.
Es **tri-dialecto** (PostgreSQL, MySQL, SQLite). Las definiciones `Job` del paso
1 no cambian.

```rust
use rustango::jobs::DatabaseJobQueue;   // = rustango::jobs::pg::PgJobQueue
use rustango::jobs::{JobQueue, JobRegistry, JobSink};
use std::sync::Arc;
use std::time::Duration;

// 1. `manage migrate` creates the job tables (each tenant's under tenancy).
//    For a pool migrate does not reach, or a worker that may start first:
DatabaseJobQueue::ensure_table(&pool).await?;

// 2. Build the queue over your pool + N workers, and start it.
let queue = Arc::new(
    DatabaseJobQueue::with_workers(pool.clone(), 4)
        .poll_interval(Duration::from_millis(50)),
);
queue.register::<WelcomeEmail>().await;
queue.start().await;

// 3. Dispatch exactly as before — now it's durable.
queue.dispatch(&WelcomeEmail { to: "ada@example.com".into() }).await?;
```

**Los payloads son JSON simple salvo que el trabajo esté sellado.** `rustango_jobs`
y `rustango_jobs_failed` guardan el payload de un trabajo simple tal como lo
pasaste. Para un trabajo que lleva un secreto, como un enlace de
restablecimiento, séllalo:

```rust,ignore
use rustango::jobs::{Job, JobError, PayloadCodec};

impl Job for SendReset {
    const NAME: &'static str = "send_reset";
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    async fn run(&self) -> Result<(), JobError> { /* ... */ Ok(()) }
}
```

Un payload sellado se guarda como `{"$rustango_sealed":1,"kid":"…","ct":"…"}`,
cifrado con `RUSTANGO_SECRET_KEY` y ligado al `NAME` del trabajo, al nombre de su
cola y, en los workers de tenant, al org id del tenant. `kid` es un id de un solo
sentido de la clave, nunca la clave. El trabajo de correo del framework está sellado.

- El despacho falla cuando la clave no está fijada, o tiene menos de 32 bytes en
  prod. En prod, arrancar una cola con un trabajo sellado y una clave así falla
  (`PgJobQueue::start` hace panic, `TenantJobs::start` devuelve un error); fuera de
  prod se registra un error. `check --deploy` lo informa.
- Una fila movida a otro tipo de trabajo, otra cola u otro tenant, o editada,
  falla con `Fatal("sealed payload failed authentication")` y va a dead-letter.
- Una fila bajo una clave que el worker no tiene (otro pod a mitad de rotación)
  se reintenta, no se ejecuta, para que un worker con esa clave la tome.
- El id de la fila no está ligado: quien puede escribir en la tabla puede copiar
  una fila sellada y hacer que se ejecute de nuevo. Sellar oculta el payload; no
  impide las repeticiones.
- Las filas de `PgJobQueue` no están ligadas a un tenant. Para una cola por
  tenant usa `TenantJobs`.
- Una fila simple para un trabajo sellado (encolada por una versión anterior)
  nunca se ejecuta: se reintenta, para que un worker de esa versión aún pueda
  tomarla, y tras `MAX_ATTEMPTS` va a dead-letter.
- `last_error` guarda texto fijo, nunca el payload, y `on_dead_letter` recibe
  `{"$rustango_sealed":1}`. Las filas muertas siguen selladas.
- El nombre del trabajo y la clave única quedan en claro. La cola en memoria
  guarda los payloads en memoria y no los sella.
- Sellar necesita la feature `email`; un trabajo sellado no compila en un build
  sin ella.
- Funciona igual en PostgreSQL, MySQL y SQLite.

Tras una rotación de clave, fija la clave antigua como
`RUSTANGO_SECRET_KEY_PREVIOUS` para que los workers aún abran las filas antiguas,
y luego ejecuta `manage reseal-jobs --apply` (tenancy: `reseal-jobs` o
`reseal-tenant-secrets` cubre el registro y cada tenant). `check --deploy` avisa
mientras haya filas que necesiten la clave antigua.

**Despachar dentro de una transacción.** Dentro de un bloque `atomic` sobre el
propio pool de la cola, `dispatch` se une al bloque: el trabajo se revierte con
él, y ningún worker despierta antes del commit. No mantengas el `TxGuard` del
bloque durante la llamada.

**Un trabajo que este proceso no conoce.** Durante un despliegue, un worker antiguo
puede encontrar un trabajo que solo tiene la versión nueva. Lo devuelve al instante,
y el trabajo no pierde ningún intento. Después el worker deja en paz ese tipo de
trabajo, para que lo tome un worker que tenga el handler. El log nombra cada tipo
así una sola vez. Si registras el handler más tarde, este worker vuelve a tomar ese
tipo.

**Recuperar workers caídos.** Si un worker muere a mitad de un trabajo, la fila
queda bloqueada hasta que un barrido la libera. Una cola iniciada barre su propio pool
al hacer `start` y luego cada `min(umbral, 60s)`, y desbloquea las filas bloqueadas
más de 5 minutos; el umbral se eleva al menos a tres heartbeats. Cámbialo con
`.reclaim_stuck_after(Duration::from_secs(600))`, o apaga el barrido con
`.no_reclaim()` y barre tú mismo:

```rust
// e.g. from a scheduled task every few minutes:
let reclaimed = DatabaseJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(300)).await?;
```

Los trabajos se ejecutan al menos una vez: un trabajo recuperado se ejecuta de nuevo,
así que indexa las escrituras propias del trabajo por `(ctx.id(), ctx.attempt())`. Una
cola solo barre sus propias filas (su `queue_name`, o las filas sin nombre en una cola
sin nombre), así que colas con nombres distintos en una misma tabla no se liberan los
trabajos entre sí. Las colas sin nombre comparten las filas sin nombre, así que las
colas sin nombre en varios procesos necesitan el mismo `heartbeat_interval`.
`reclaim_stuck_jobs` barre las filas de todas las colas.

Un trabajo en curso renueva su bloqueo cada `heartbeat_interval` (10 s por
defecto), así que mantén el umbral muy por encima. Las horas de bloqueo salen
del reloj de la base de datos, así que hosts con relojes desfasados coinciden.
`reclaim_stuck_jobs` no conoce el heartbeat, así que no sube su umbral;
`Duration::ZERO` libera todos los bloqueos.

**Un trabajo vivo recuperado puede ejecutarse en dos workers a la vez.** Si un
heartbeat se atasca (pool agotado, un bloqueo de escritura largo en SQLite), un
barrido libera un trabajo que sigue en marcha y otro worker lo arranca. Las
escrituras de la primera ejecución en la fila se descartan, pero sus efectos
externos no. Pasa `ctx.idempotency_key(..)` a los sistemas externos y usa
`(ctx.id(), ctx.attempt())` como token de fencing: el intento crece en cada
recogida. Cada recogida gasta un intento,
así que un trabajo que tumba a su worker va a dead-letter cuando se agotan las
`MAX_ATTEMPTS` ejecuciones. Un trabajo que hace panic es un fallo `Retryable`; el
worker sigue funcionando.

Tanto el flujo dispatch-and-run como `reclaim_stuck_jobs` se prueban con
dogfooding contra SQLite en `jobs_sqlite_live.rs`.

---

## ¿Quién inició este job?

Una tarea en segundo plano no tiene petición a su alrededor. Sin ayuda, una fila de auditoría escrita por un job diría `system`, y «¿quién borró a este cliente?» no tendría respuesta. Por eso las colas llevan junto al job una pequeña instantánea de la petición: quién lo provocó (la fuente de auditoría), el override de zona horaria y los nombres de esquema del tenant. `InMemoryJobQueue` la toma en `dispatch`, el `Scheduler` en `every()`, y la cola de Postgres la guarda en la columna `context` de `rustango_jobs`.

Una transacción, un token CSRF o una etiqueta de log nunca se copian: pertenecen a una sola petición. Para tu propio `tokio::spawn`, lleva la instantánea a mano:

```rust
use rustango::core::task_context::TaskContext;

let ctx = TaskContext::capture(); // still on the request here
tokio::spawn(ctx.install(async move {
    // audit rows written here name the person who started the request
}));
```

---

## Trabajos con multi-tenancy

Los trabajos de cada tenant viven en su propia `rustango_jobs` (su base de
datos, o su esquema de Postgres) y se ejecutan en su propio pool.
**`TenantJobs`** ejecuta los workers de cada tenant activo con un presupuesto
por proceso. Un tenant creado o reactivado más tarde obtiene workers sin
reiniciar, y los trabajos de un tenant desactivado esperan hasta que vuelva a
estar activo.

```rust
use rustango::jobs::{JobRegistry as _, TenantJobs};
use std::num::NonZeroUsize;

let jobs = TenantJobs::new()
    .workers(NonZeroUsize::new(8).unwrap())   // jobs at once in this process
    .per_tenant(NonZeroUsize::MIN);           // jobs at once per tenant, per process
jobs.register::<WelcomeEmail>().await;
rustango::email::jobs::register_email_job(&jobs, cfg).await;   // framework jobs too

rustango::manage::Cli::new()
    .tenancy()
    .tenant_jobs(jobs)
    // .api(..) and the rest of your chain
    .run()
    .await?;
```

`tenant_jobs` arranca los workers cuando la flota está migrada, y los detiene
después del drain del servidor, antes de `on_shutdown`.
`server::Builder::tenant_jobs` hace lo mismo sin `Cli`. Un binario que solo
ejecuta workers los arranca él mismo:

```rust
let running = jobs.start(pools.clone()).await?;   // pools: Arc<TenantPools<_>>
// ... until SIGTERM:
running.shutdown().await;   // one grace period for every tenant
```

**Despacho.** Un handler toma `Extension<TenantJobs>` y despacha en su tenant:

```rust
use axum::{http::StatusCode, Extension, Json};
use rustango::jobs::{JobSink as _, TenantJobs};
use rustango::tenancy::extractors::TenantScope;

async fn signup(
    t: TenantScope,
    Extension(jobs): Extension<TenantJobs>,
    Json(form): Json<Signup>,
) -> Result<StatusCode, AppError> {
    jobs.on(&t).dispatch(&WelcomeEmail { to: form.email }).await?;
    Ok(StatusCode::ACCEPTED)
}
```

`on` toma un `Tenant`, un `TenantScope` o el `JobTenant` de un trabajo en
curso. El tenant es el que el resolver o el worker vinculó, nunca un campo que
puedas editar. Dentro de un bloque `atomic` sobre el pool del tenant, el
trabajo se une al bloque, y el worker despierta después del commit. El código
que tiene un `Org`, como una tarea programada, usa
`jobs.for_org(&org, &pools).await?`, que rechaza un `Org` no leído del registro.

**Dentro de un trabajo.** `ctx.tenant()` nombra el tenant y su pool, y
`ctx.enqueue` pone en la cola un trabajo siguiente para el mismo tenant:

```rust
use rustango::core::Column as _;
use rustango::jobs::{Dispatch, JobCtx, JobError, JobRegistry as _};
use rustango::sql::FetcherPool as _;

jobs.register_with(|job: CloseInvoice, ctx: JobCtx| async move {
    let t = ctx.tenant().ok_or_else(|| JobError::Fatal("not a tenant job".into()))?;
    let lines = InvoiceLine::objects()
        .where_(InvoiceLine::invoice_id.eq(job.invoice_id))
        .fetch(t.pool())
        .await
        .map_err(|e| JobError::Retryable(e.to_string()))?;
    let receipt = SendReceipt { lines: lines.len() };
    ctx.enqueue(&receipt, Dispatch::now()).await?;
    Ok(())
})
.await;
```

Las escrituras por `t.pool()` registran la fuente de auditoría del tenant y
usan sus nombres de alias de esquema, como en `with_tenant`.
`JobDeadLetter::tenant` nombra el tenant de un trabajo muerto. Ambos llevan el
id del registro junto al slug, así que un tenant purgado y uno nuevo con el
mismo slug se distinguen.

### Un primer trabajo para cada tenant

`on_tenant_ready` ejecuta tu función (un *hook*) cuando las tablas de trabajos de un
tenant están listas. Es el momento de poner en la cola el primer trabajo de un
tenant. Un tenant que crees más tarde también lo recibe, sin reiniciar:

```rust
use rustango::jobs::{Dispatch, UniqueKey};

jobs.on_tenant_ready(|ready| async move {
    // The key keeps it at one waiting job, however often the hook runs.
    let once = Dispatch::now().unique(UniqueKey::new("nightly-report")?);
    ready.enqueue(&NightlyReport, once).await?;
    Ok(())
});
```

Piensa en la recepción de un hotel: todo huésped nuevo pasa por ella, también el que
llega a medianoche. Las reglas:

- Ponlo antes de `start`. Varios hooks se ejecutan en el orden en que los añadiste.
- Puede ejecutarse más de una vez para un tenant: en cada proceso, tras un reinicio,
  y cuando un tenant vuelve o se muda a otra base de datos. Haz que la segunda vez no
  haga daño, como la clave única de arriba.
- Si devuelve un error, hace panic o tarda más de 10 segundos, el log lo dice y se
  ejecuta otra vez: tras 1 segundo, luego 2, 4, y así hasta 5 minutos. Los trabajos
  del tenant siguen corriendo entre los intentos, y los demás tenants nunca esperan.
- Recibe el pool del tenant, `ready.pool()`, nunca el del registro. Que sea corto: para
  un trabajo largo, pon un trabajo en la cola.

### Cómo encuentran los workers a los tenants

- Un tenant inactivo se sondea con una lectura simple, en su pool en caché o
  en un pool pequeño propio (2 conexiones como máximo, cerrado tras el sondeo).
  Un tenant con trabajo pasa a su pool en caché. Un sondeo nunca desaloja un
  pool de peticiones ni crea un archivo SQLite.
- La espera entre sondeos de un tenant inactivo se duplica de 1 s hasta
  `idle_poll_max` (5 minutos por defecto), con ±10 % de jitter (un pequeño
  desfase al azar, para no leer todos los tenants en el mismo momento). Un trabajo
  diferido no tiene jitter: su tenant se sondea a la hora exacta del trabajo.
- Un despacho por `on` o `for_org` en este proceso despierta a su tenant al
  instante. Un tenant ocupado ejecuta una porción (8 trabajos o 250 ms) y luego
  pasa al final de la fila.
- La lista de orgs se vuelve a leer cuando este proceso escribe
  `rustango_orgs`, cuando la huella del registro cambia (cada
  `RUSTANGO_HOST_GEN_CHECK_SECS`, 5 s por defecto), y al menos cada 10 s (30 s
  sin sondeo), así que una `database_url` o un esquema editado también llega a
  los workers.

| Trabajo despachado por | Recogido tras |
|---|---|
| este proceso (`on`, `for_org`) | al instante |
| otro proceso, tenant ocupado | la porción en curso |
| otro proceso, tenant inactivo | hasta `idle_poll_max` |
| cualquiera, con `dispatch_at(when)` | `when` |

`idle_poll_max` es el compromiso: una espera más corta encuentra antes los
trabajos de otros procesos, a cambio de una lectura por tenant inactivo y por
espera. Con 1.000 tenants y el valor por defecto, son unas 3 lecturas por
segundo en total.

### Tenants retirados o rotos

- Un tenant desactivado, borrado o aparcado por una migración fallida se
  detiene: sus trabajos en curso reciben la señal de parada y
  `shutdown_grace`, luego se abortan y se devuelven en el pool en que corrían.
  Sus trabajos en cola esperan y corren cuando vuelve a estar activo.
- Un tenant sin tablas de trabajos se vuelve a comprobar con backoff (5 s a 5
  minutos). Un tenant de esquema nunca usa las tablas de trabajos de `public`.
- Un tenant cuyo login no puede usar sus tablas de trabajos, o cuyo rol de
  esquema no tiene sus permisos, se registra con el arreglo,
  `ensure-tenant-roles --tenant <slug>`. Los workers nunca crean un rol por su
  cuenta.
- Un tenant que no logra conectar espera con backoff de 1 s a 5 minutos. Cada
  paso tarda 5 s como máximo, así que un tenant roto nunca frena a los demás.
- Para retirar un tenant: desactívalo, espera 10 s (30 s sin sondeo de la
  huella) más `shutdown_grace`, y luego purga su almacenamiento. Los workers
  nunca vuelven a crear el almacenamiento de un tenant.

### Dimensionamiento

- `workers` (8 por defecto) limita los trabajos simultáneos en este proceso,
  sumando todos los tenants. `per_tenant` (1 por defecto) limita un tenant por
  proceso; con P procesos, un tenant ejecuta hasta P × `per_tenant` trabajos.
- Un tenant que ejecuta trabajos ocupa su pool en caché: mantén
  `max_cached_database_pools` (o `max_cached_scoped_pools`) al menos en
  `workers` más los tenants que tus peticiones usan a la vez.
- El sondeo de un tenant fuera de caché resuelve su URL, así que cachea un
  resolver de secretos que llame a un vault.
- Las filas bloqueadas más tiempo que `reclaim_stuck_after` (5 minutos por
  defecto, al menos el timeout de adquisición del pool más tres heartbeats) se
  desbloquean cuando se sondea su tenant. Los workers no escriben nada en el
  registro.
- Los sondeos corren en 4 plazas propias, aparte de `workers`: un tenant que
  no responde nunca ocupa la plaza de un trabajo.
- Un apagado tarda como mucho `shutdown_grace`, más medio segundo para
  devolver los trabajos abortados.

### Colas con nombre

Cada tenant tiene una cola sin nombre. Puedes añadir más, por ejemplo una cola
`bulk` para importaciones grandes, para que el trabajo lento nunca bloquee los
correos rápidos. Piensa en las cajas del supermercado: un carro lleno en una
caja no detiene la caja rápida.

```rust
use std::num::NonZeroUsize;
use rustango::jobs::{JobSink as _, QueueLimits, QueueName, TenantJobs};

let bulk = QueueName::new("bulk")?;
let jobs = TenantJobs::new()
    .workers(NonZeroUsize::new(8).unwrap())
    .queue(
        QueueLimits::new(bulk.clone())
            .per_tenant(NonZeroUsize::new(2).unwrap()) // jobs por tenant, por proceso
            .workers(NonZeroUsize::new(4).unwrap()),   // como mucho 4 de los 8 workers
    );

// En un handler:
jobs.on(&t).queue(bulk).dispatch(&ImportFile { id }).await?;
```

- Un nombre de cola tiene de 1 a 64 caracteres: `a-z`, `0-9`, `_`, `-`, `.` y `:`.
- `per_tenant` (1 por defecto) limita los jobs de un tenant en esa cola en un
  proceso. `workers` limita toda la cola sobre todos los tenants; por defecto
  puede usar todos los workers.
- Si una cola está llena, el turno del tenant toma un job de sus otras colas.
  Nunca espera un sitio mientras tiene un worker.
- Un job de seguimiento (`ctx.enqueue`) va a la cola del job que lo creó.
- La cola sin nombre nunca ejecuta jobs de una cola con nombre. Puedes enviar
  a una cola que este proceso no ejecuta: otro proceso la ejecuta. El log avisa
  una vez.

### Límites sobre todos los procesos

Con varios pods, `per_tenant` cuenta por pod. Dos límites cuentan sobre todos
los pods, porque cuentan las filas en marcha en la propia `rustango_jobs` del
tenant. No hace falta Redis ni otra base de datos.

```rust
use std::num::NonZeroU32;
use rustango::jobs::{Dispatch, JobLimit, JobSink as _, TenantJobs};

// Como mucho 3 jobs de un tenant a la vez, sobre todos los pods y colas.
let jobs = TenantJobs::new().per_tenant_cluster(NonZeroU32::new(3).unwrap());

// Como mucho 2 jobs con esta clave a la vez, por ejemplo por servidor de correo.
let limit = JobLimit::new("smtp:mail.example.com", NonZeroU32::new(2).unwrap())?;
jobs.on(&t).enqueue(&SendMail { to }, Dispatch::now().limit(limit)).await?;
```

- Una clave cubre todos los tipos de job y colas de un tenant. Cada job en
  espera se compara con su propio máximo.
- Un job con límite se reclama a través de una tabla de una fila,
  `rustango_job_gate` (una *puerta*: solo pasa un worker a la vez). `migrate` la
  crea en cada tenant, junto con las columnas `limit_key` y `limit_max`. Sin
  ellas, un envío con límite se rechaza con la solución, y los workers nunca
  ejecutan un job con límite sin su límite.
- Si la puerta está ocupada, el worker devuelve su sitio y lo intenta de nuevo
  en unos 50 ms. Si un límite está lleno, el tenant espera 250 ms y luego hasta
  5 s. Un job que termina en este proceso lo despierta antes.
- Un job con límite que tiene sitio pasa en su turno según `run_at`. Así, una
  fila larga de jobs libres nunca lo manda al final.
- Con `reclaim_stuck_after`, un sitio que un proceso muerto dejó bloqueado se
  libera en todas las colas, también en las que este proceso no ejecuta.
- Coste: un job sin límite no paga nada extra. Un job con límite necesita unas
  4 idas y vueltas a la base de datos en PostgreSQL en vez de 1.
- `DatabaseJobQueue` e `InMemoryJobQueue` también respetan `Dispatch::limit`.
- Un job muerto con límite guarda su clave en `rustango_jobs_failed`.

El límite se cumple cuando todos los workers de la tabla usan 0.98 con los
mismos ajustes. Actualiza todos los workers antes de usar límites. Un hueco:
si un reclaim libera un job cuyo worker en realidad sigue vivo (ver
`reclaim_stuck_after`), ese job puede correr un momento junto a uno nuevo.

### Sin el supervisor

Una `DatabaseJobQueue` sobre el pool de un tenant (`pools.scoped_pool(&org)`)
sigue funcionando, solo para ese tenant. Conserva ese pool, así que una
`database_url` editada o `TenantPools::invalidate` nunca la alcanza, y los
tenants nuevos no reciben workers. Prefiere `TenantJobs`.

**Qué no hacer.** Una sola cola sobre el pool del registro con un campo
`org_id` en el payload pone los trabajos de todos los tenants en una tabla
compartida, y deja que cada `run()` recuerde volver a acotar. Un solo
re-acotado olvidado es una escritura entre tenants.

**Contexto ambiental: solo fuente de auditoría, zona horaria y nombres de alias de esquema.**
`InMemoryJobQueue` los captura en `dispatch` y el scheduler en `every()`, y
ambos los reinstalan alrededor de la ejecución. `PgJobQueue` los guarda en
`rustango_jobs.context`; `ensure_table` añade la columna a una tabla
antigua. Sin la columna, los trabajos corren como `AuditSource::System`.
Los nombres de alias son los nombres de base propios del tenant bajo [`[tenancy.schema_aliases]`](schema-aliases.md), así que las consultas de un trabajo los usan. Una cola guarda los nombres del tenant a cuya tabla va el trabajo, y los nombres propios de un worker de tenant ganan sobre los guardados. Ninguna cola lleva sesión.

Una fuente puesta por el admin del tenant nombra a un usuario de ese tenant:
solo se registra en las escrituras por el pool que `tenancy::with_tenant` (o
`for_each_tenant`, o el `t.pool()` de un trabajo de tenant) entrega para ese
tenant. Las demás escrituras, incluidas las de otro pool dentro, registran
`system`:

```rust
rustango::tenancy::with_tenant(&pools, &org, |pool| async move {
    note.insert(&pool).await
})
.await??;
```

`with_tenant` entrega el pool en caché del tenant, o un pool pequeño propio que
se cierra cuando la closure termina.

---

## Barridos programados con multi-tenancy

El mismo problema de «un worker no es un request» golpea al trabajo *basado en
el tiempo*, y los propios helpers de barrido del framework son donde muerde:
`MediaManager::purge_orphans`, `orm::audit::cleanup_older_than` y
`orm::prunable::prune_all` toman **un solo pool**, y cada tabla que tocan es por
tenant. Un pool significa un tenant — y un pool del registry en modo esquema
significa solo `public`, mientras las filas de cada tenant se acumulan y el
barrido igual informa éxito.

Haz el fan-out con **`for_each_tenant`**, que resuelve el pool propio de cada
tenant activo y sigue adelante cuando uno falla:

```rust
use rustango::tenancy::for_each_tenant;

let opts = &opts;
let sweep = for_each_tenant(&pools, move |_org, pool| async move {
    rustango::orm::prunable::prune_all(&pool, opts).await
})
.await?;

tracing::info!(ok = sweep.succeeded(), failed = sweep.failed(), "nightly prune");
for (slug, err) in sweep.errors() {
    tracing::warn!(%slug, %err, "tenant prune failed");
}
```

Un tenant roto — credencial rotada, base de datos inalcanzable — queda
registrado en el informe en lugar de abortar la ejecución, de modo que no puede
dejar sin barrer a los tenants que van después. Cada tenant recibe su pool en
caché, o un pool pequeño propio cerrado tras su paso, así que un barrido nunca
desaloja un pool de peticiones. Las orgs inactivas se omiten.
`purge_orphans` es el único barrido que sale de la base de datos (borra objetos
de almacenamiento), así que tiene `purge_orphans_dry_run`: la misma consulta,
sin borrar nada — vale la pena mirarlo antes de cablear el barrido real.

`TenantJobs` desbloquea por sí mismo las filas atascadas, pero no purga
`rustango_jobs_failed`. Purga según un horario, y desbloquea con tu propio
umbral si no ejecutas workers de tenant:

```rust
use rustango::jobs::DatabaseJobQueue;
use std::time::Duration;

let sweep = for_each_tenant(&pools, |_org, pool| async move {
    DatabaseJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(600)).await?;
    DatabaseJobQueue::purge_failed_jobs(&pool, Duration::from_secs(30 * 86_400)).await
})
.await?;
```

Si proteges el barrido para que solo una réplica lo ejecute, **acota el lock por
tenant**:

```rust
use rustango::cache::CacheScope;

let tenant = TenantSlug::of(&org).expect("a registry org");
let lock = CacheScope::for_tenant(cache.clone(), &tenant).locks();
// Tick every minute; this runs once per UTC day across replicas.
lock.once_per_period("nightly_prune", day, || prune(&org)).await;
```

Sin acotar, todos los tenants compiten por un único `lock:nightly_prune`: el
primero gana y el resto se omite durante toda la TTL, en silencio — un acquire
rechazado es el resultado esperado, así que no se registra nada. Es una carencia conocida.

## Apagado del scheduler

`Handle::shutdown().await` detiene los bucles de tareas y espera a los trabajos en
curso, hasta `Scheduler::shutdown_grace` (10 s por defecto). Los trabajos que sigan
corriendo después se cancelan. También libera sus bloqueos `once_per_period`, así que
haz `await` antes de que `main` retorne. Un kill brusco (SIGKILL, OOM) no libera
nada: la ventana se mantiene hasta que acaba su TTL.

```rust
let handle = Scheduler::new()
    .shutdown_grace(Duration::from_secs(30))
    // .every(..) tasks
    .start();
// Con SIGTERM:
handle.shutdown().await;
```

---

## Referencia

**Backends**

| Backend | Usar para | ¿Sobrevive al reinicio? |
|---|---|---|
| `InMemoryJobQueue` | un solo proceso, dev, tests | no |
| `DatabaseJobQueue` (`PgJobQueue`) | producción; multi-worker / multi-réplica | sí (tabla `rustango_jobs`) |

**`JobError`**

| Variante | Efecto |
|---|---|
| `Retryable(String)` | reencolar con backoff exponencial, hasta `MAX_ATTEMPTS` |
| `Fatal(String)` | omitir reintentos → dead-letter de inmediato |
| `Queue(String)` | error interno de la cola (serialización/registro) |
| `TableMissing { table }` | falta una tabla de trabajos; ejecuta `ensure_table` |
| `Store(ExecError)` | falló la lectura o escritura propia de la cola |

**Traits de cola:** `JobRegistry` tiene `register::<T>()` y
`register_with::<T, _, _>(handler)`. `JobSink` tiene `dispatch(&payload)`,
`dispatch_at(&payload, when)`, `enqueue(&payload, Dispatch)` y `cancel(&id)`.
`JobQueue` añade `start()`, `shutdown()` y `pending_count()` (trabajos
esperando a ser recogidos). Importa el trait cuyo método llamas. `TenantJobs`
es un `JobRegistry`, y `TenantJobs::on` devuelve un `JobSink`.
`Job::run_with` recibe un `JobCtx` (`id`, `attempt`, `stopping`, `enqueue`, `pool`, y `tenant` en
los workers de tenant). `TenantJobs` tiene también `on_tenant_ready`. Ambas colas tienen `on_dead_letter` y
`shutdown_grace`. `DatabaseJobQueue` añade `ensure_table`,
`with_workers`, `new`, `poll_interval`, `heartbeat_interval`,
`queue_name`, `reclaim_stuck_after`, `no_reclaim`,
`reclaim_stuck_jobs` y `purge_failed_jobs`.
`jobs::inmemory_from_settings(&settings.jobs)` construye una `InMemoryJobQueue`
con `[jobs] concurrency` workers (4 por defecto).

**Constantes de `Job`**

| Constante | Por defecto | Qué hace |
|---|---|---|
| `NAME` | obligatoria | Lleva una fila a su handler. Única por cola. |
| `MAX_ATTEMPTS` | `5` | Una ejecución más cuatro reintentos, luego dead-letter. |
| `PAYLOAD` | `PayloadCodec::Plain` | `PayloadCodec::Sealed` cifra el payload ([payloads sellados](#la-cola-persistente-producción)). |

**Hooks de `Cli`**

| Método | Feature | Qué hace |
|---|---|---|
| `Cli::jobs(\|init\| ..)` | `jobs` | Construye la cola de la app cuando el arranque ha migrado la base. Los handlers reciben `Extension<Arc<Q>>`. |
| `Cli::scheduler(\|init\| ..)` | `jobs` + `scheduler` | Registra un `Scheduler`; se arranca después de la cola y se detiene antes. |
| `Cli::mailer(m)` | `email` | El único mailer del proceso; si no, `[mail] backend` lo construye. Los handlers reciben `Extension<BoxedMailer>`. |
| `Cli::tenant_jobs(jobs)` | `tenancy` + `jobs-postgres` | Workers para cada tenant activo ([abajo](#trabajos-con-multi-tenancy)). |

`JobsInit` da al builder `pool()`, `mailer()` (`email`), `settings()`
(`config`) y `tier()`, un `env::Tier` leído de `RUSTANGO_ENV` (`dev` si no está
fijada, `production` se lee como `prod`). El builder devuelve un
`JobsInitError`: `Table(ExecError)` cuando falla la tabla de trabajos, o
`JobsInitError::other(e)` para todo lo demás; ambos detienen el arranque.

| Error | Cuándo |
|---|---|
| `JobsUnderTenancy` | `Cli::jobs` con `Cli::tenancy()`. |
| `SchedulerUnderTenancy` | `Cli::scheduler` con `Cli::tenancy()`. |
| `WorkersError::NothingToRun` | `run-workers` sin cola ni planificador registrados. |
| `WorkersError::NeedsEngineV2` | `run-workers` en un proyecto con motor v1 sin `[migrate] boot = "off"`. |

Un mailer cuyo `Mailer::is_process_local()` es `true` (`ConsoleMailer`,
`InMemoryMailer`) guarda el correo en el proceso. En el tier prod `Cli` lo
rechaza; en otros registra un aviso. Un mailer que escribes devuelve `false`
por defecto.

---

## Véase también

- [Planificador](manage.md) — para trabajo recurrente *basado en el tiempo*
  a intervalo fijo (`Scheduler::every` + `Duration`; no hay expresiones cron), en
  contraste con los trabajos bajo demanda.
- [Horarios](schedules.md) — una crate complementaria: trabajos a horas fijas (también cron y
  zonas horarias), un inicio por periodo con muchos servidores, se cambian en el admin.
- [Correo](email.md) — la carga de trabajo canónica del «hazlo en un trabajo».
- [Caché](caching.md) — la otra manera de mantener rápidos los handlers de
  peticiones.
- [Signals](orm.md) — hooks fire-and-forget que a menudo *despachan* un trabajo.
- [Comandos de tenancy](manage.md#comandos-de-tenancy) — el provisionamiento de los
  tenants para los que `TenantJobs` ejecuta workers.
