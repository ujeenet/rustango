# Hintergrund-Jobs

Manche Arbeit sollte nicht während eines Requests passieren — eine
Willkommens-E-Mail senden, einen Upload skalieren, eine Drittanbieter-API
synchronisieren. Es inline zu tun lässt den Benutzer warten und koppelt die
Response an einen unzuverlässigen externen Aufruf. Ein **Hintergrund-Job**
verschiebt diese Arbeit auf eine Queue: der Handler kehrt sofort zurück, und ein
Pool von Workern führt den Job Augenblicke später aus, mit **automatischen
Retries** und einem **Dead-Letter**-Pfad für Fehlschläge — eine Task-Queue,
vollständig in Rust.

[![Background jobs in Rustango: a handler dispatches a Job onto a queue, worker tasks run it, retryable failures back off and retry, fatal ones go to a dead-letter handler](../img/jobs.png)](../img/jobs.png)

> **Ein Begriff hier neu für dich?** *Queue*, *Worker*, *Retry/Backoff*,
> *Dead-Letter* — siehe das [Glossar](glossary.md).

> **Quelle:** `rustango::jobs` (`Job`, `JobQueue`, `InMemoryJobQueue`,
> `JobError`, `JobDeadLetter`) und `rustango::jobs::DatabaseJobQueue` (die
> tabellengestützte Queue, Alias von `pg::PgJobQueue`) — hinter der
> `jobs`-Feature; `DatabaseJobQueue` und `make:worker` brauchen zusätzlich
> `jobs-postgres` (beide in `batteries`, nicht im Standardsatz).
>
> **Ausführbare Version:** die In-Memory-, Retry- und Dead-Letter-Snippets sind
> aus [`jobs_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/jobs_doc.rs) kopiert
> (`cargo test -p rustango --test jobs_doc`); die persistente Queue wird per
> Dogfooding auf SQLite durch
> [`jobs_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/jobs_sqlite_live.rs)
> erprobt (`cargo test -p rustango --features sqlite,jobs-postgres --test jobs_sqlite_live`).

## Inhaltsverzeichnis

- [Schritt 1 — Einen Job definieren](#schritt-1--einen-job-definieren)
- [Schritt 2 — Eine Queue starten](#schritt-2--eine-queue-starten)
- [Schritt 3 — Aus einem Handler dispatchen](#schritt-3--aus-einem-handler-dispatchen)
- [Schritt 4 — In deine App verdrahten](#schritt-4--in-deine-app-verdrahten) — das vollständige Beispiel
- [Verzögerte, abbrechbare und eindeutige Jobs](#verzögerte-abbrechbare-und-eindeutige-jobs)
- [Die Worker laufen lassen (CLI + Produktion)](#die-worker-laufen-lassen-cli--produktion)
- [Retries und Backoff](#retries-und-backoff)
- [Der Job-Kontext: ID, Versuch, Stopp](#der-job-kontext-id-versuch-stopp)
- [Der Dead-Letter-Handler](#der-dead-letter-handler)
- [Lauf-Historie](#lauf-historie)
- [Die Jobs-Seite im Admin](#die-jobs-seite-im-admin)
- [Die persistente Queue (Produktion)](#die-persistente-queue-produktion)
- [Wer hat diesen Job gestartet?](#wer-hat-diesen-job-gestartet)
- [Jobs unter Multi-Tenancy](#jobs-unter-multi-tenancy)
- [Geplante Sweeps unter Multi-Tenancy](#geplante-sweeps-unter-multi-tenancy)
- [Scheduler-Shutdown](#scheduler-shutdown)
- [Referenz](#referenz)
- [Siehe auch](#siehe-auch)

---

## Schritt 1 — Einen Job definieren

Ein Job ist ein serialisierbares Struct, das `Job` implementiert. Die Payload
ist das, was in die Queue gestellt wird (nach JSON serialisiert); `run()` ist
die Arbeit. `NAME` routet eine in die Queue gestellte Payload zurück zu ihrem
Handler, er muss also eindeutig sein.

Erzeuge ein Gerüst mit der CLI — `cargo run -- make:job WelcomeEmail` schreibt
`src/welcome_email.rs`; füge `pub mod welcome_email;` zu `src/lib.rs` hinzu — oder
schreibe es von Hand:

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

`run()` bekommt nur das Payload: keinen Datenbank-Pool, keinen Mailer. Lege also
ins Payload, was der Job braucht, etwa die Adresse.
[Schritt 4](#schritt-4--in-deine-app-verdrahten) gibt dem Job einen Mailer, damit
er wirklich senden kann.

`run()` gibt zurück:

- `Ok(())` — erledigt.
- `Err(JobError::Retryable(msg))` — transient; der Worker wiederholt mit
  Backoff.
- `Err(JobError::Fatal(msg))` — permanent; überspringe Retries, Dead-Letter es
  sofort.

Überschreibe `const MAX_ATTEMPTS: u32 = 3;` auf dem Impl, um die Obergrenze für
**Gesamtversuche** zu ändern — nicht für Retries. Der Standard 5 bedeutet einen
ersten Lauf plus vier Retries; `MAX_ATTEMPTS = 3` ergibt zwei Retries. `0` zählt
als `1`: der Job läuft einmal.

Braucht ein Handler Zustand, den das Payload nicht tragen kann, etwa einen
Mailer, registriere ihn mit `queue.register_with(move |job: WelcomeEmail, _ctx| async move { … })`.
Diese Closure läuft anstelle von `Job::run` und kann Werte halten, die du in sie
verschiebst. Beide eingebauten Queues können das. Schritt 4 zeigt ein
vollständiges Beispiel.

`Job` und `JobQueue` nutzen natives `async fn`: Schreibe `async fn run(&self)` wie oben, ohne `#[async_trait]` und ohne `async-trait`-Abhängigkeit. Nur ein Trait, den du als `dyn` nutzt, etwa ein Auth-Backend, braucht weiter `#[async_trait]`.

---

## Schritt 2 — Eine Queue starten

Für einen einzelnen Prozess (und für Dev und Tests) führt `InMemoryJobQueue`
Jobs auf tokio-Worker-Tasks aus — ohne Datenbank. **Registriere jeden Job-Typ,
dann `start()` die Worker** (Jobs werden nicht aufgenommen, bis du es tust):

```rust
use rustango::jobs::{InMemoryJobQueue, JobQueue, JobRegistry};
use std::sync::Arc;

let queue = Arc::new(InMemoryJobQueue::with_workers(4));   // 4 worker tasks
queue.register::<WelcomeEmail>().await;                    // before start/dispatch
queue.start().await;

// ... app runs ...

queue.shutdown().await;   // on shutdown: drain in-flight jobs, then stop
```

`shutdown()` gibt laufenden Jobs eine Schonfrist (`shutdown_grace`, Standard 5s),
bricht sie dann ab und stellt sie zurück in die Queue. Wartende Jobs und
geparkte Retries bleiben in der Queue, und ein erneutes `start()` nimmt sie auf.

Jobs sind **at-least-once**. Ein laufender Job sieht den Stopp über
[`JobCtx::stopping`](#der-job-kontext-id-versuch-stopp), und
ein abgebrochener Job läuft wieder von vorn (die DB-Queue gibt ihre Zeile frei,
auch wenn der Job gerade fertig war). Der Abbruch verbraucht einen Versuch.
Mache jeden Job idempotent.

Behalte den `Arc<InMemoryJobQueue>` in deinem App-State, damit Handler ihn
erreichen können.

> **In-Memory bedeutet In-Memory.** In der Queue stehende oder in Bearbeitung
> befindliche Jobs gehen **beim Neustart verloren**. Für alles, dessen Verlust
> du dir nicht leisten kannst, verwende die [persistente
> Queue](#die-persistente-queue-produktion).

---

## Schritt 3 — Aus einem Handler dispatchen

Sobald die Queue läuft, ist das Dispatchen ein einziger Aufruf — er stellt in
die Queue und kehrt sofort zurück, sodass der Request nicht auf die Arbeit
wartet:

```rust
queue.dispatch(&WelcomeEmail { to: "ada@example.com".into() }).await?;
```

Ein Worker nimmt ihn auf und führt `run()` Augenblicke später aus. Durchgängig
verifiziert: alle drei dispatchten Jobs laufen auf den Workern.

```rust
for to in ["a@example.com", "b@example.com", "c@example.com"] {
    queue.dispatch(&WelcomeEmail { to: to.into() }).await.unwrap();
}
// → all three WelcomeEmail::run() calls execute on the worker pool
```

---

## Verzögerte, abbrechbare und eindeutige Jobs

`dispatch_at` stellt einen Job zur späteren Ausführung in die Queue und gibt
seine `JobId` zurück. Speichere die ID (`id.to_string()`); `cancel` entfernt den
Job, bis ein Worker ihn startet:

```rust
use rustango::jobs::{Dispatch, JobId, JobSink, UniqueKey};

let when = chrono::Utc::now() + chrono::Duration::days(7);
let id = queue.dispatch_at(&DeleteAccount { user_id: 42 }, when).await?;
account.deletion_job = Some(id.to_string());

// Later, maybe from another process:
let id: JobId = stored.parse()?;
let dropped = queue.cancel(&id).await?;   // false once the job runs or ran
```

`enqueue` nimmt alle Optionen entgegen. Ein `UniqueKey` hält pro Job-Typ und
Key einen Job in der Queue oder in Ausführung; ein zweiter Dispatch gibt
`Enqueued::Duplicate` mit der ID des ersten Jobs zurück und stellt nichts in
die Queue:

```rust
let key = UniqueKey::new(format!("delete-account:{}", user.id))?;
let queued = queue
    .enqueue(&DeleteAccount { user_id: user.id }, Dispatch::at(when).unique(key))
    .await?;
let id = queued.id();   // the new job, or the one already queued
```

- `cancel` entfernt auch einen Job, der auf einen Retry wartet. Einen laufenden
  Job stoppt es nie.
- Ein Key hat 1 bis 200 Zeichen, ohne führende oder nachfolgende Leerzeichen,
  und wird auf jedem Backend exakt verglichen (Groß-/Kleinschreibung zählt).
  Er ist wieder frei, sobald sein Job fertig ist, im Dead-Letter landet oder
  abgebrochen wird.
- Auf der Datenbank-Queue braucht ein Key die Spalte `unique_key`, die
  `ensure_table` hinzufügt; bis dahin wird ein eindeutiger Dispatch
  abgelehnt.
- In einem `atomic`-Block halten beide Queues den Key ab dem `enqueue`: Ein
  zweiter im Block gibt `Duplicate` zurück, und ein Rollback gibt ihn frei.

---

## Schritt 4 — In deine App verdrahten

Die Schritte 1–3 zusammengesetzt, für die App aus [Erste Schritte](getting-started.md):
gib dem Job einen Mailer, registriere ihn **einmalig beim Boot**, starte die Worker,
übergib die Queue an eine Route und drain beim Shutdown.

Zuerst die Job-Datei. Sie behält den `WelcomeEmail`-Job aus Schritt 1 und fügt
zwei Dinge hinzu: eine `register`-Funktion und eine `/signup`-Route.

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

`mailer` ist ein `Arc`, also übergibt `&*mailer` den Mailer darin.

Dann `src/main.rs`. Das ist die generierte Datei aus Erste Schritte, ergänzt um
die Queue. Der Scaffolder legt den Rumpf in `run()`; die Zeilen kommen dorthin.
Die mit `NEW` markierten Zeilen sind neu — behalte die Admin- und
Settings-Zeilen:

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

Probiere es mit `cargo run` aus, und in einem zweiten Terminal:

```bash
curl -X POST http://localhost:8080/signup \
     -H "content-type: application/json" \
     -d '{"email":"ada@example.com"}'
```

Der Request antwortet sofort mit `201`. Mit dem Standard-Mail-Backend (Konsole)
erscheint die E-Mail einen Moment später im Terminal des Servers.

Um eine `Email` zu senden, die du im Handler baust, brauchst du keinen eigenen
Job-Typ: `rustango::email::jobs::register_email_job` und `dispatch_email` erledigen
das mit zwei Aufrufen. Siehe
[Sie außerhalb des Requests versenden](email.md#sie-außerhalb-des-requests-versenden).

> **Den Drain in `on_shutdown` legen, nicht hinter `run()`.** Frühere
> Fassungen dieses Beispiels riefen `queue.shutdown()` in der Zeile *nach* `run()` auf, und die konnte
> nie ausgeführt werden: SIGTERM wurde nirgends behandelt, ein Stopp durch den
> Orchestrator beendete den Prozess also sofort. `run()` kehrt jetzt beim
> Signal zurück — aber `on_shutdown` bleibt der richtige Ort, weil der Hook
> auch auf dem Tenancy-Pfad läuft und korrekt gegen den Drain des Servers
> geordnet ist.

> **Speichere den konkreten Queue-Typ.** Der `JobQueue`-Trait ist **nicht
> object-safe** (seine `register`/`dispatch` sind generisch), du kannst also
> nicht `Arc<dyn JobQueue>` im State halten — behalte den konkreten
> `Arc<InMemoryJobQueue>` (oder `Arc<DatabaseJobQueue>`).

### Ein Job, der die Datenbank liest

`Cli::jobs` baut die Queue, sobald `runserver` die Datenbank migriert hat, so dass
ein Job den Pool des Servers halten kann. Der Builder bekommt ein `JobsInit`: den
Pool, den einen Mailer der App (`Cli::mailer`, sonst `[mail] backend`), die
Einstellungen und den Tier. `Cli` startet die Queue, gibt sie Handlern als
`Extension<Arc<DatabaseJobQueue>>` und ruft ihr `shutdown()` nach dem Drain auf,
vor `on_shutdown`:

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
`Cli::jobs` ist für eine App mit einer Datenbank: mit `Cli::tenancy()` wird es
abgelehnt (`JobsUnderTenancy`), weil seine Job-Tabelle in der Registry läge, in
die Worker nie schreiben. Für Arbeit in der Datenbank jedes Tenants nimm
[`Cli::tenant_jobs`](#jobs-unter-multi-tenancy). Auf dem Prod-Tier stoppt ein
`console`- oder `memory`-Mailer den Start.

---

## Die Worker laufen lassen (CLI + Produktion)

`start()` spawnt die Worker als **tokio-Tasks innerhalb des aktuellen
Prozesses**. Wenn du also deine App mit der CLI startest — `cargo run` (das den
Server ausführt) — laufen die Worker direkt daneben. Für die meisten Apps ist
das alles, was du brauchst: **ein Prozess bedient Requests *und* leert die
Queue**; es gibt keinen separaten Worker-Befehl.

```bash
cargo run                 # starts the server AND the in-process workers
cargo run -- make:job WelcomeEmail   # scaffold a new job type
```

### `run-workers`, dasselbe Binary ohne HTTP

Ein Binary, das seine Queue mit `Cli::jobs` (oder `Cli::tenant_jobs` mit
`Cli::tenancy()`) und, ohne Tenancy, seinen Scheduler mit `Cli::scheduler`
registriert, kann nur diese laufen lassen:

```bash
cargo run -- run-workers
```

Es migriert nie: Es wartet, bis die Datenbank (unter
Tenancy die Registry und jeder Tenant) jede Migration dieses Binarys hat, startet
dann die Queue und den Scheduler und bindet keinen Port, außer du verlangst [Probes](#probes-für-run-workers). Das braucht ein Projekt
mit Engine v2; auf Engine v1, oder um das Warten zu überspringen, setze
`[migrate] boot = "off"`. `[migrate] database_url` wird für das Warten wie beim
Start genutzt. Die Hooks `seed` und `before_serve` laufen nicht. Es loggt jede
Minute `workers running` auf `rustango::workers`. Es schreibt nichts in die
Registry: Die Startprüfungen, die es ausführt, lesen nur.

Bei SIGTERM stoppt es den Scheduler, dann die Queue oder Queues (laufende Jobs
enden innerhalb der Shutdown-Frist der Queue), dann führt es `on_shutdown` aus.
Ohne registrierte Queue und ohne Scheduler endet es mit einem Fehler.
`runserver` startet den Scheduler auch, außer es bekommt `--no-scheduler`; gib
Web-Pods also das Flag, wenn Worker woanders laufen:

```rust
Cli::new()
    .jobs(|init| async move { /* die Queue bauen */ })
    .scheduler(|init| {
        let s = Scheduler::new();
        s.every("sweep", Duration::from_secs(300), || async { /* .. */ });
        s
    })
```

`Cli::scheduler` wird mit `Cli::tenancy()` abgelehnt (`SchedulerUnderTenancy`):
sein Pool wäre der der Registry. `every` des Schedulers tickt ab dem eigenen Start
jedes Prozesses, lass also einen `run-workers`-Pod dafür laufen oder schütze die
Aufgabe mit `once_per_period`. Mit Tenancy starte deine eigene Schleife in
[`Cli::tenant_tasks`](tenancy.md#tenant-pools-in-einer-hintergrundaufgabe), das
den Pool jedes Tenants bekommt.

#### Probes für `run-workers`

Eine *Probe* ist eine kleine HTTP-Frage, die Kubernetes deinem Pod immer wieder
stellt: „Lebst du?“ und „Bist du bereit?“. Ein Worker hat keinen Webserver, also
antwortet normalerweise nichts. Gib ihm eine Adresse, dann beantwortet er
diese zwei Fragen und sonst nichts:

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

| Pfad | Antwort |
|---|---|
| `/health` | 200, sobald der Prozess startet, auch während er lange auf Migrationen wartet. 503, wenn sich die Hauptschleife von `run-workers` oder, mit Tenancy, die Schleife, die die Tenant-Jobs verteilt, 30 Sekunden nicht bewegt hat. Kubernetes startet den Pod dann neu. |
| `/ready` | 503, während er auf Migrationen wartet und während er stoppt. 200, wenn die Worker laufen und die Datenbank antwortet (mit Tenancy: die Registry). |

`/health` beobachtet den Prozess, nicht deine Jobs: Ein langsamer Job lässt es
nicht fehlschlagen, eine ausgefallene Datenbank auch nicht. Ein Neustart würde
das nicht reparieren.

Die Adresse kommt aus `--probe-addr`, dann aus der Variable
`RUSTANGO_PROBE_ADDR`, dann aus `probe_addr` unter `[workers]` in der
Einstellungsdatei. Ist der Port belegt, stoppt der Prozess sofort und sagt es. Die
Antworten enthalten nur einen Status, keine Namen und keine Fehler. Lass den
Port trotzdem nur im Cluster erreichbar.

### Ein dedizierter Worker-Prozess (Produktion)

Im großen Maßstab willst du die Worker oft **getrennt** von der Web-Ebene — damit
ein Traffic-Spike keine Jobs aushungern kann und du beide unabhängig skalierst.
Mit der [persistenten Queue](#die-persistente-queue-produktion) zieht jeder Prozess
aus derselben `rustango_jobs`-Tabelle, führe also einfach ein zweites,
serverloses Binary aus, das die Queue baut, startet und bis zu einem Signal
blockiert. `cargo run -- make:worker Worker` schreibt ein Gerüst. Hier öffnet der
Worker seinen eigenen Pool, also kann seine `register_with`-Closure den Pool und
den Mailer halten. Der Job liest das `Post`-Model aus Erste Schritte:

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

Deploye es als eigenen Container/Service und skaliere auf **N Replicas** — sie
ziehen alle sicher aus der geteilten Tabelle. Der Web-Prozess muss dann nur noch
`dispatch`, muss aber jeden Job-Typ, den er sendet, `register`n (ohne `start()`), oder seine Queue mit `.allow_unregistered_dispatch()` bauen; ein nicht registrierter Dispatch wird abgelehnt. Eine gestartete Queue gibt die Zeilen eines abgestürzten Workers selbst frei (siehe
[Abgestürzte Worker wiederherstellen](#die-persistente-queue-produktion)).

Zwei verschiedene Queues auf einer Tabelle (etwa ein Mailer und ein Report-Runner
mit eigenen Handlern) greifen sich gegenseitig die Jobs. Gib jeder mit
`.queue_name("mailer")` auf der dispatchenden und der arbeitenden Seite einen
eigenen Namen: Eine benannte Queue führt nur ihre Jobs aus, eine unbenannte nur
unbenannte Jobs. Worker von vor `queue_name` ignorieren es und führen auch
benannte Jobs aus: Stoppe sie, bevor du auf eine benannte Queue dispatchst.

---

## Retries und Backoff

Ein Job, der `Retryable` zurückgibt, wird mit **exponentiellem Backoff** (1s, 2s,
4s, 8s, …, gedeckelt bei 1024s) erneut in die Queue gestellt, bis `MAX_ATTEMPTS`
Gesamtversuche aufgebraucht sind. Verwende es für transiente Fehler — einen
Timeout, eine rate-limitierte API, einen Deadlock:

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

Der zugrunde liegende Test dispatcht einen Job, der einmal fehlschlägt und dann
gelingt, und stellt sicher, dass er **mehr als einmal lief und schließlich
gelang** — das Retry findet tatsächlich statt.

Um die Wartezeit für jeden Job eines Typs zu ändern, überschreibe
`fn retry_backoff(failed_attempt: u32) -> Duration` im Impl
(`failed_attempt` ist 0 nach dem ersten Lauf). Um die Obergrenze oder die
Wartezeit aus dem Payload zu setzen, überschreibe `fn max_attempts(&self) -> u32`
oder `fn retry_delay(&self, failed_attempt: u32) -> Duration`; standardmäßig
liefern sie `MAX_ATTEMPTS` und `retry_backoff`. Die Obergrenze wird beim
Dispatch gelesen. `jobs::exponential_backoff(base, failed_attempt)` ist die
Standardkurve mit eigener Basis: `base`, pro Fehlschlag verdoppelt, gedeckelt bei
`base · 1024`.

---

## Der Job-Kontext: ID, Versuch, Stopp

Beide Queues rufen `Job::run_with(&self, ctx: &JobCtx)` auf. Standardmäßig ruft es
`run()` auf, also laufen Jobs, die nur `run` implementieren, unverändert. Überschreibe
es, um Folgendes zu lesen:

- `ctx.id()` — die ID des Jobs, bei jedem Retry dieselbe. Nur in ihrer Queue eindeutig.
- `ctx.idempotency_key(scope)` — die ID unter deinem Scope, für ein externes System.
- `ctx.attempt()` — 1 beim ersten Lauf, 2 beim ersten Retry.
- `ctx.stopping()` / `ctx.is_stopping()` — die Queue fährt herunter; beende den Job
  innerhalb von `shutdown_grace`, sonst wird der Lauf abgebrochen und neu eingereiht.
  In der Datenbank-Queue feuern sie auch, wenn der Lauf seinen Lease verloren hat
  (`ctx.lease_lost()`): ein anderer Worker hat die Zeile übernommen, also früh
  aufhören, denn das Ergebnis dieses Laufs wird verworfen.

Nutze `idempotency_key` als Schlüssel für ein externes System, damit eine
wiederholte Abbuchung nicht doppelt abbucht. Die ID der Datenbank-Queue ist die
Zeilen-ID plus ihr Einreihungszeitpunkt, eine neu angelegte Tabelle wiederholt sie
also nicht. Tenants mit eigener Job-Tabelle beginnen trotzdem bei Zeile 1; übergib
daher einen Scope, der die Tabellen unterscheidet, etwa den Tenant-Slug:

```rust
use rustango::jobs::{Job, JobCtx, JobError};

impl Job for ChargeCard {
    const NAME: &'static str = "charge_card";

    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("ChargeCard runs through run_with".into()))
    }

    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        let key = ctx.idempotency_key(&self.tenant);   // bei jedem Retry derselbe Schlüssel
        stripe_charge(self.order_id, self.cents, &key)
            .await
            .map_err(|e| JobError::Retryable(e.to_string()))
    }
}
```

Ein Handler, der an `register_with` übergeben wird, bekommt den Payload und den
`JobCtx`: `register_with(|job: T, ctx: JobCtx| async move { … })`.

### Ein Job, der einen weiteren Job startet

Manchmal endet ein Job, und ein zweiter muss beginnen, wie bei einem Läufer, der
den Staffelstab übergibt. Der zweite Job ist ein *Folge-Job*. Reihe ihn mit
`ctx.enqueue` ein:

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

- Der Folge-Job geht in die Queue, aus der dieser Job kam. Auf dem Worker eines
  Tenants geht er an denselben Tenant. Du musst die Queue nicht mitführen.
- Das geht mit jeder eingebauten Queue. Ein Job-Typ ohne Handler wird dort mit
  einem Fehler abgelehnt.
- `ctx.pool()` ist die Datenbank dieser Queue (auf dem Worker eines Tenants die
  des Tenants). Es ist eine `Option`: Die In-Memory-Queue hat keine Datenbank,
  dort ist es `None`.
- In einem `atomic`-Block auf `ctx.pool()` (einer Transaktion: alles wird
  gespeichert oder nichts) wird der Folge-Job zusammen mit deinen anderen
  Schreibvorgängen gespeichert. Vor dem Commit sieht ihn kein Worker. Der Block
  braucht eine eigene Kopie des Kontexts, rufe also vorher `ctx.clone()` auf.

---

## Der Dead-Letter-Handler

Wenn ein Job seine Retries erschöpft — oder sofort `Fatal` zurückgibt — wird er
an den **Dead-Letter**-Callback übergeben, statt zu verschwinden. Registriere
einen (vor `start`), um den Fehlschlag zu loggen, zu alarmieren oder zu
persistieren:

```rust
queue
    .on_dead_letter(|dl| async move {
        // dl: JobDeadLetter { name, payload, attempts, error, tenant }
        tracing::error!(job = dl.name, attempts = dl.attempts, error = %dl.error,
                        "job dead-lettered");
    })
    .await;
```

Ein `Fatal`-Fehler überspringt Retries und landet hier beim ersten Versuch:

```rust
async fn run(&self) -> Result<(), JobError> {
    Err(JobError::Fatal("unprocessable payload".into()))   // → dead-letter now
}
```

Der Test bestätigt, dass der Callback für einen `Fatal`-Job genau einmal
feuert, mit intaktem `name` und `error` des Jobs.

Auf der Datenbank-Queue wandert ein toter Job zuerst nach `rustango_jobs_failed`
(Name, Payload, Versuche, Fehler, Kontext, Queue-Name und Unique-Key), danach läuft
der Callback. Ein paniker oder fehlender Callback verliert nichts. Der Callback läuft
höchstens einmal: Ein Absturz zwischen dem Verschieben und dem Callback überspringt
ihn, behandle also die Tabelle, nicht den Callback, als Protokoll. Lösche alte Zeilen
nach Plan:

```rust
DatabaseJobQueue::purge_failed_jobs(&pool, Duration::from_secs(30 * 86_400)).await?;
```

`migrate` legt beide Tabellen an, wie `ensure_table`. Eine Queue weigert sich, Jobs zu dispatchen oder
auszuführen (`JobError::TableMissing`), bis beide Tabellen existieren, daher braucht
auch eine handgeschriebene Migration sie (Postgres-Typen; MySQL nutzt `JSON` /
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

## Lauf-Historie

Die Beschreibung der Lauf-Historie (wann lief ein Job, wie lange, wie ging er aus)
gibt es zurzeit nur auf Englisch: [Run history](https://github.com/ujeenet/rustango/blob/main/docs/jobs.md#run-history-when-did-it-run-and-how-long).

---

## Die Jobs-Seite im Admin

Der Admin hat eine Seite für Hintergrund-Jobs. Öffne `/admin/__jobs` (dein
Admin-Präfix, dann `/__jobs`). Ein **Job** ist eine Aufgabe für einen Worker,
zum Beispiel „sende diese E-Mail“. Die Seite zeigt die Jobs der Datenbank,
die dieser Admin nutzt: die App-Datenbank, oder im Tenant-Admin die eigene
Datenbank des Tenants.

Die Seite hat drei Reiter, einen pro **Zustand** (wo ein Job gerade steht):

| Reiter | Was es heißt |
|---|---|
| Dead | Er ist endgültig fehlgeschlagen. Von selbst läuft er nicht mehr. |
| Waiting | Der Job wartet auf einen Worker. Ein Job, der fehlschlug und es erneut versucht, wartet auch hier, mit seinem letzten Fehler. |
| Running | Ein Worker hat ihn gerade. Das Abzeichen „out of attempts“ heißt: keine Versuche mehr übrig. |

Dead ist der erste Reiter, denn deshalb öffnet man die Seite. Klicke auf eine
Job-ID für die Details: Typ, Queue, Versuche, Zeiten, der Worker, der ihn hält,
und der ganze Fehler.

Du kannst nach Job-Typ und Queue filtern. Ein Filter muss genau passen. Bei
einer großen Tabelle sieht ein Filter die 2.000 neuesten Jobs des Reiters an.
Die Seite sagt dir, wenn es mehr geben kann, und „next“ geht weiter.

### Was du tun kannst

| Knopf | Wann | Was passiert |
|---|---|---|
| Retry | Ein toter Job | Er wartet wieder, **mit derselben Job-ID**, und ist sofort fällig. Er bekommt seine Versuche neu: ein Job mit `MAX_ATTEMPTS = 5` bekommt 5 weitere Läufe. |
| Cancel | Ein wartender Job | Er wird entfernt und läuft nicht. Ein Job, der schon läuft, lässt sich nicht abbrechen. |
| Delete | Ein toter Job, oder ein lebender ohne Versuche, den gerade kein Worker ausführt | Die Zeile wird endgültig entfernt. |

Retry behält die Zahl der Versuche. Im Job steigt `ctx.attempt()` also weiter:
ein Job, der nach 1 Lauf starb, sieht beim ersten Retry `2`. Ein Lauf, den ein
Worker verlor, kann noch irgendwo arbeiten, und ein Retry stoppt ihn nicht.
**Mach Handler idempotent**: zwei Läufe müssen sicher sein. Schreibt dein Job
in ein anderes System, nimm Job-ID und Versuch als Schlüssel für diesen
Schreibvorgang.

Ein Worker im selben Prozess startet einen Retry sofort. Ein Worker in einem
anderen Prozess findet ihn bei seiner nächsten Prüfung (bei einem Tenant-Worker
bis zu `idle_poll_max`, standardmäßig 5 Minuten).

Manche Retrys werden abgelehnt, und die Seite sagt warum:

- Ein anderer wartender Job hält denselben Unique-Key. Die Seite verlinkt ihn.
- Die tote Zeile ist sehr alt und hat keine Einreihzeit. Starte stattdessen einen neuen Job.
- Der Jobs-Tabelle fehlt eine Spalte, die der Job braucht. Führe `migrate` aus, dann Retry.

### Wer was darf

Vier Berechtigungen (Codenames) schützen die Seite. Ein Superuser hat alle.

| Codename | Erlaubt dir |
|---|---|
| `rustango_jobs.view` | Die Seite, die Fehler und die Größen sehen |
| `rustango_jobs.view_payload` | Die Eingabe eines Jobs (seinen Payload) sehen |
| `rustango_jobs.manage` | Retry und Cancel |
| `rustango_jobs.delete` | Delete |

```rust
// Dieser Benutzer darf schauen und Retry nutzen, aber nicht löschen.
let admin = rustango::admin::Builder::new(pool)
    .with_user_perms(["rustango_jobs.view".to_owned(), "rustango_jobs.manage".to_owned()])
    .build();
```

Admin-Staff-Logins können nur `view` und `manage` haben. Ein schreibgeschützter
Admin (`.read_only(["rustango_jobs"])` oder `.read_only_all()`) zeigt die Seite
ohne Knöpfe. Die Tabellenliste des Admins (`show_only`) versteckt diese Seite
nicht: das tun die Codenames. `migrate` legt die vier Codenames in jedem Tenant
an.

Der Pfad `__jobs` gehört dieser Seite. Ein Model mit der Tabelle `__jobs`
stoppt den Admin-Build mit einer klaren Meldung. Benenne die Tabelle um.

### Was die Seite nie zeigt

- Ein **versiegelter** Payload (ein Job mit `PayloadCodec::Sealed`) wird nie
  geöffnet. Die Seite zeigt nur „sealed“, die Schlüssel-ID und die Größe.
- Ein normaler Payload braucht `view_payload`. Ohne siehst du nur die Größe.
- Vom Kontext des Jobs zeigt die Seite nur „queued by“.

Jede Aktion schreibt einen Eintrag ins Audit-Log („Activity“). Er behält
Job-Typ, Queue, Versuche und Größen, dazu Länge und Hash des Fehlers. Nie den
Fehlertext oder den Payload: ein Fehler kann persönliche Daten zitieren, und
das Audit-Log lebt länger.

### Jobs, die bleiben müssen

Ein Job-Typ kann verlangen, dass die Seite ihn nicht abbricht oder löscht.
Retry geht trotzdem. Das Schedules-Crate macht das für seinen Clock-Job:

```rust
rustango::inventory::submit! { rustango::jobs::ProtectedJob::new("app:clock") }
```

Die Seite zeigt nur die Datenbank-Queue (`DatabaseJobQueue`, `TenantJobs`).
Die In-Memory-Queue lebt in einem Prozess, also kann keine Seite sie zeigen.

---

## Die persistente Queue (Produktion)

`InMemoryJobQueue` ist Einzelprozess und vergisst beim Neustart. Für echte
Deployments — mehrere Worker, mehrere Replicas, Jobs, die einen Absturz
überstehen müssen — verwende **`DatabaseJobQueue`** (derselbe Typ wie
`PgJobQueue`). Jobs leben in einer `rustango_jobs`-Tabelle; Worker nehmen sie
innerhalb einer Transaktion auf (`FOR UPDATE SKIP LOCKED` auf PostgreSQL und
MySQL, ein einzelnes `UPDATE … RETURNING` auf SQLite), es ist also über
Prozesse hinweg sicher. Sie ist **tri-dialektisch** (PostgreSQL, MySQL, SQLite).
Die `Job`-Definitionen aus Schritt 1 bleiben unverändert.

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

**Payloads sind einfaches JSON, außer der Job ist versiegelt.** `rustango_jobs` und
`rustango_jobs_failed` halten das Payload eines einfachen Jobs so, wie du es
übergeben hast. Versiegle einen Job, der ein Geheimnis trägt, etwa einen
Link zum Zurücksetzen:

```rust,ignore
use rustango::jobs::{Job, JobError, PayloadCodec};

impl Job for SendReset {
    const NAME: &'static str = "send_reset";
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    async fn run(&self) -> Result<(), JobError> { /* ... */ Ok(()) }
}
```

Ein versiegeltes Payload wird als `{"$rustango_sealed":1,"kid":"…","ct":"…"}`
gespeichert, verschlüsselt unter `RUSTANGO_SECRET_KEY` und gebunden an den
`NAME` des Jobs, den Namen seiner Queue und, bei Tenant-Workern, die Org-ID des
Tenants. `kid` ist eine Einweg-ID des Schlüssels, nie der Schlüssel. Der
E-Mail-Job des Frameworks ist versiegelt.

- Dispatch scheitert, wenn der Schlüssel fehlt oder auf prod kürzer als 32 Bytes ist.
  Auf prod scheitert der Start einer Queue mit einem versiegelten Job und so einem
  Schlüssel (`PgJobQueue::start` paniert, `TenantJobs::start` gibt einen Fehler
  zurück); außerhalb von prod wird ein Fehler geloggt. `check --deploy` meldet es.
- Eine Zeile, die zu einer anderen Job-Art, Queue oder einem anderen Tenant
  verschoben oder bearbeitet wurde, scheitert mit
  `Fatal("sealed payload failed authentication")` und landet im Dead-Letter.
- Eine Zeile unter einem Schlüssel, den der Worker nicht hat (ein anderer Pod
  mitten in der Rotation), wird erneut versucht, nicht ausgeführt, sodass ein
  Worker mit diesem Schlüssel sie nehmen kann.
- Die Zeilen-ID ist nicht gebunden: Wer in die Tabelle schreiben kann, kann eine
  versiegelte Zeile kopieren und erneut laufen lassen. Versiegeln verbirgt das
  Payload; es verhindert keine Wiederholungen.
- `PgJobQueue`-Zeilen sind an keinen Tenant gebunden. Für eine Queue pro Tenant
  nimm `TenantJobs`.
- Eine einfache Zeile für einen versiegelten Job (von einem älteren Release
  eingereiht) läuft nie: Sie wird erneut versucht, sodass ein Worker dieses
  Releases sie noch nehmen kann, und nach `MAX_ATTEMPTS` landet sie im Dead-Letter.
- `last_error` hält festen Text, nie das Payload, und `on_dead_letter` bekommt
  `{"$rustango_sealed":1}`. Tote Zeilen bleiben versiegelt.
- Job-Name und Unique-Key bleiben im Klartext. Die In-Memory-Queue hält Payloads
  im Speicher und versiegelt sie nicht.
- Versiegeln braucht das Feature `email`; ein versiegelter Job kompiliert in
  einem Build ohne es nicht.
- Es arbeitet auf PostgreSQL, MySQL und SQLite gleich.

Setze nach einer Schlüsselrotation den alten Schlüssel als
`RUSTANGO_SECRET_KEY_PREVIOUS`, damit Worker ältere Zeilen noch öffnen, und führe
dann `manage reseal-jobs --apply` aus (Tenancy: `reseal-jobs` oder
`reseal-tenant-secrets` deckt die Registry und jeden Tenant ab). `check --deploy`
warnt, solange Zeilen noch den alten Schlüssel brauchen.

**Dispatch innerhalb einer Transaktion.** Innerhalb eines `atomic`-Blocks auf dem
eigenen Pool der Queue tritt `dispatch` dem Block bei: Der Job wird mit ihm
zurückgerollt, und kein Worker wacht vor dem Commit auf. Halte den `TxGuard` des
Blocks nicht über den Aufruf hinweg.

**Ein Job, den dieser Prozess nicht kennt.** Während eines Deploys kann ein alter
Worker auf einen Job treffen, den nur das neue Release hat. Er legt den Job sofort
zurück, und der Job verliert keinen Versuch. Danach lässt der Worker diesen
Job-Typ in Ruhe, damit ein Worker mit dem Handler ihn nehmen kann. Das Log nennt
jeden solchen Typ einmal. Registrierst du den Handler später, nimmt dieser Worker
den Typ wieder.

**Abgestürzte Worker wiederherstellen.** Stirbt ein Worker mitten im Job, bleibt
die Zeile gesperrt, bis ein Sweep sie freigibt. Eine gestartete Queue fegt ihren
eigenen Pool beim `start` und danach alle `min(Schwelle, 60s)` und entsperrt Zeilen,
die länger als 5 Minuten gesperrt sind; die Schwelle wird auf mindestens drei
Heartbeats angehoben. Ändere sie mit
`.reclaim_stuck_after(Duration::from_secs(600))`, oder schalte den Sweep mit
`.no_reclaim()` ab und fege selbst:

```rust
// e.g. from a scheduled task every few minutes:
let reclaimed = DatabaseJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(300)).await?;
```

Jobs laufen mindestens einmal: Ein freigegebener Job läuft erneut, also schlüssle die
eigenen Schreibzugriffe des Jobs auf `(ctx.id(), ctx.attempt())`. Eine Queue fegt nur
ihre eigenen Zeilen (ihren `queue_name`, oder die unbenannten Zeilen bei einer
unbenannten Queue); verschieden benannte Queues auf einer Tabelle geben also die Jobs
der anderen nicht frei. Unbenannte Queues teilen sich die unbenannten Zeilen, daher
brauchen unbenannte Queues in mehreren Prozessen dasselbe `heartbeat_interval`.
`reclaim_stuck_jobs` fegt die Zeilen aller Queues.

Ein laufender Job erneuert seine Sperre alle `heartbeat_interval` (Standard 10 s),
halte die Schwelle also deutlich darüber. Sperrzeiten kommen von der Uhr der
Datenbank, daher stimmen Hosts mit abweichenden Uhren überein.
`reclaim_stuck_jobs` kennt den Heartbeat nicht und hebt seine Schwelle
daher nicht an; `Duration::ZERO` gibt jede Sperre frei.

**Ein freigegebener, noch laufender Job kann auf zwei Workern gleichzeitig
laufen.** Stockt ein Heartbeat (erschöpfter Pool, lange SQLite-Schreibsperre),
gibt ein Sweep einen laufenden Job frei, und ein anderer Worker startet ihn. Die
Schreibzugriffe des ersten Laufs auf die Zeile werden verworfen, seine Wirkungen
nach außen nicht. Gib `ctx.idempotency_key(..)` an externe Systeme weiter und
nutze `(ctx.id(), ctx.attempt())` als Fencing-Token: der Versuch wächst bei
jeder Aufnahme. Jede Aufnahme verbraucht einen Versuch,
ein Job, der seinen Worker abstürzen lässt, landet also im Dead-Letter, sobald
`MAX_ATTEMPTS` Läufe verbraucht sind. Ein Job, der paniert, ist ein
`Retryable`-Fehlschlag; der Worker läuft weiter.

Sowohl der Dispatch-and-Run-Fluss als auch `reclaim_stuck_jobs` werden per
Dogfooding gegen SQLite in `jobs_sqlite_live.rs` erprobt.

---

## Wer hat diesen Job gestartet?

Um eine Hintergrundaufgabe gibt es keine Anfrage. Ohne Hilfe würde eine Audit-Zeile, die ein Job schreibt, `system` sagen, und „wer hat diesen Kunden gelöscht?“ hätte keine Antwort. Deshalb tragen die Queues einen kleinen Schnappschuss der Anfrage mit dem Job: wer ihn ausgelöst hat (die Audit-Quelle), die Zeitzonen-Überschreibung und die Schemanamen des Tenants. `InMemoryJobQueue` nimmt ihn bei `dispatch`, der `Scheduler` bei `every()`, und die Postgres-Queue speichert ihn in der Spalte `context` von `rustango_jobs`.

Eine Transaktion, ein CSRF-Token oder ein Log-Label wird nie kopiert: Sie gehören zu einer Anfrage. Für dein eigenes `tokio::spawn` trägst du den Schnappschuss von Hand mit:

```rust
use rustango::core::task_context::TaskContext;

let ctx = TaskContext::capture(); // still on the request here
tokio::spawn(ctx.install(async move {
    // audit rows written here name the person who started the request
}));
```

---

## Jobs unter Multi-Tenancy

Die Jobs jedes Tenants liegen in seiner eigenen `rustango_jobs` (seiner
Datenbank oder seinem Postgres-Schema) und laufen auf seinem eigenen Pool.
**`TenantJobs`** betreibt die Worker für jeden aktiven Tenant mit einem Budget
pro Prozess. Ein später angelegter oder reaktivierter Tenant bekommt Worker ohne
Neustart, und die Jobs eines deaktivierten Tenants warten, bis er wieder aktiv
ist.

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

`tenant_jobs` startet die Worker, sobald die Flotte migriert ist, und stoppt
sie nach dem Drain des Servers, vor `on_shutdown`. `server::Builder::tenant_jobs`
macht dasselbe ohne `Cli`. Ein reines Worker-Binary startet sie selbst:

```rust
let running = jobs.start(pools.clone()).await?;   // pools: Arc<TenantPools<_>>
// ... until SIGTERM:
running.shutdown().await;   // one grace period for every tenant
```

**Dispatch.** Ein Handler nimmt `Extension<TenantJobs>` und dispatcht auf
seinem Tenant:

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

`on` nimmt einen `Tenant`, einen `TenantScope` oder den `JobTenant` eines
laufenden Jobs. Der Tenant ist der, den der Resolver oder der Worker gebunden
hat, nie ein Feld, das du ändern kannst. In einem `atomic`-Block auf dem Pool
des Tenants tritt der Job dem Block bei, und der Worker wacht nach dem Commit
auf. Code, der ein `Org` hält, etwa ein geplanter Task, nutzt
`jobs.for_org(&org, &pools).await?`; ein `Org`, das nicht aus der Registry
gelesen wurde, wird abgelehnt.

**In einem Job.** `ctx.tenant()` nennt den Tenant und seinen Pool, und
`ctx.enqueue` reiht einen Folge-Job für denselben Tenant ein:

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

Schreibvorgänge über `t.pool()` erfassen die Audit-Quelle des Tenants und
nutzen seine Schema-Alias-Namen, wie in `with_tenant`. `JobDeadLetter::tenant`
nennt den Tenant eines toten Jobs. Beide tragen neben dem Slug die Registry-Id,
so dass ein gelöschter Tenant und ein neuer mit demselben Slug unterscheidbar
sind.

### Ein erster Job für jeden Tenant

`on_tenant_ready` führt deine Funktion (einen *Hook*) aus, sobald die Job-Tabellen
eines Tenants bereit sind. Das ist der Moment, den ersten Job eines Tenants
einzureihen. Ein Tenant, den du später anlegst, bekommt ihn auch, ohne Neustart:

```rust
use rustango::jobs::{Dispatch, UniqueKey};

jobs.on_tenant_ready(|ready| async move {
    // The key keeps it at one waiting job, however often the hook runs.
    let once = Dispatch::now().unique(UniqueKey::new("nightly-report")?);
    ready.enqueue(&NightlyReport, once).await?;
    Ok(())
});
```

Stell dir den Empfang eines Hotels vor: Jeder neue Gast kommt dort vorbei, auch
der, der um Mitternacht anreist. Die Regeln:

- Setze ihn vor `start`. Mehrere Hooks laufen in der Reihenfolge, in der du sie
  hinzugefügt hast.
- Er kann für einen Tenant mehrmals laufen: in jedem Prozess, nach einem Neustart
  und wenn ein Tenant zurückkommt oder in eine andere Datenbank umzieht. Sorge
  dafür, dass der zweite Lauf nicht schadet, wie oben der eindeutige Schlüssel.
- Gibt er einen Fehler zurück, paniert er oder dauert er länger als 10 Sekunden,
  steht das im Log, und er läuft erneut: nach 1 Sekunde, dann 2, 4 und so weiter
  bis 5 Minuten. Die Jobs des Tenants laufen zwischen den Versuchen weiter, und
  andere Tenants warten nie.
- Er bekommt den Pool des Tenants, `ready.pool()`, nie den der Registry. Halte ihn
  kurz und reihe für lange Arbeit einen Job ein.

### Wie Worker Tenants finden

- Ein untätiger Tenant wird mit einem einfachen Lesezugriff abgefragt, auf
  seinem gecachten Pool oder auf einem kleinen eigenen Pool (höchstens 2
  Verbindungen, nach der Abfrage geschlossen). Ein Tenant mit Arbeit wechselt
  auf seinen gecachten Pool. Eine Abfrage verdrängt nie einen Request-Pool und
  legt nie eine SQLite-Datei an.
- Die Wartezeit zwischen Abfragen eines untätigen Tenants verdoppelt sich von
  1 s bis `idle_poll_max` (Standard 5 Minuten), mit ±10 % Jitter (einer
  kleinen zufälligen Verschiebung, damit nicht alle Tenants im selben Moment
  gelesen werden). Ein verzögerter Job hat keinen Jitter: Sein Tenant wird genau
  zur Zeit des Jobs abgefragt.
- Ein Dispatch über `on` oder `for_org` in diesem Prozess weckt seinen Tenant
  sofort. Ein beschäftigter Tenant läuft eine Scheibe (8 Jobs oder 250 ms) und
  stellt sich dann hinten an.
- Die Org-Liste wird neu gelesen, wenn dieser Prozess `rustango_orgs`
  schreibt, wenn sich der Registry-Fingerprint bewegt (alle
  `RUSTANGO_HOST_GEN_CHECK_SECS`, standardmäßig 5 s), und mindestens alle 10 s
  (30 s ohne Poll), so dass auch eine geänderte `database_url` oder ein
  geändertes Schema die Worker erreicht.

| Job dispatcht von | Aufgenommen nach |
|---|---|
| diesem Prozess (`on`, `for_org`) | sofort |
| einem anderen Prozess, Tenant beschäftigt | der laufenden Scheibe |
| einem anderen Prozess, Tenant untätig | bis zu `idle_poll_max` |
| jedem, mit `dispatch_at(when)` | `when` |

`idle_poll_max` ist der Kompromiss: Eine kürzere Wartezeit findet Jobs anderer
Prozesse früher, zum Preis eines Lesezugriffs pro untätigem Tenant und
Wartezeit. Bei 1.000 Tenants und dem Standard sind das insgesamt etwa 3
Lesezugriffe pro Sekunde.

### Entfernte und kaputte Tenants

- Ein Tenant, der deaktiviert, gelöscht oder von einer fehlgeschlagenen
  Migration geparkt wird, stoppt: Seine laufenden Jobs bekommen das Stoppsignal
  und `shutdown_grace`, werden dann abgebrochen und auf dem Pool zurückgegeben,
  auf dem sie liefen. Seine wartenden Jobs bleiben und laufen, wenn er wieder
  aktiv ist.
- Ein Tenant ohne Job-Tabellen wird mit Backoff erneut geprüft (5 s bis 5
  Minuten). Ein Schema-Tenant nutzt nie die Job-Tabellen von `public`.
- Ein Tenant, dessen Login seine Job-Tabellen nicht nutzen darf oder dessen
  Schema-Rolle ihre Rechte fehlen, wird mit der Lösung geloggt:
  `ensure-tenant-roles --tenant <slug>`. Worker richten nie selbst eine Rolle ein.
- Ein Tenant, der sich nicht verbinden kann, wartet mit Backoff von 1 s bis 5
  Minuten. Jeder Schritt dauert höchstens 5 s, so dass ein kaputter Tenant die
  anderen nie aufhält.
- Einen Tenant entfernen: deaktivieren, 10 s (30 s ohne Fingerprint-Poll) plus
  `shutdown_grace` warten, dann seinen Speicher löschen. Worker legen den
  Speicher eines Tenants nie wieder an.

### Dimensionierung

- `workers` (Standard 8) begrenzt die gleichzeitig laufenden Jobs in diesem
  Prozess über alle Tenants. `per_tenant` (Standard 1) begrenzt einen Tenant
  pro Prozess; mit P Prozessen läuft ein Tenant also bis zu P × `per_tenant`
  Jobs.
- Ein Tenant, der Jobs ausführt, hält seinen gecachten Pool: Setze
  `max_cached_database_pools` (bzw. `max_cached_scoped_pools`) mindestens auf
  `workers` plus die Tenants, die deine Requests gleichzeitig nutzen.
- Eine Abfrage eines nicht gecachten Tenants löst seine URL auf; cache also
  einen Secrets-Resolver, der einen Vault aufruft.
- Zeilen, die länger als `reclaim_stuck_after` gesperrt sind (Standard 5
  Minuten, mindestens Pool-Acquire-Timeout plus drei Heartbeats), werden
  entsperrt, wenn ihr Tenant abgefragt wird. Worker schreiben nichts in die
  Registry.
- Abfragen laufen auf 4 eigenen Plätzen, getrennt von `workers`: ein Tenant,
  der nicht antwortet, belegt nie den Platz eines Jobs.
- Ein Shutdown dauert höchstens `shutdown_grace`, plus eine halbe Sekunde, um
  die abgebrochenen Jobs zurückzugeben.

### Benannte Queues

Jeder Tenant hat eine Queue ohne Namen. Du kannst weitere anlegen, zum Beispiel
eine Queue `bulk` für große Importe. So blockiert langsame Arbeit nie schnelle
E-Mails. Denk an die Kassen im Supermarkt: ein voller Wagen an einer Kasse hält
die Schnellkasse nicht auf.

```rust
use std::num::NonZeroUsize;
use rustango::jobs::{JobSink as _, QueueLimits, QueueName, TenantJobs};

let bulk = QueueName::new("bulk")?;
let jobs = TenantJobs::new()
    .workers(NonZeroUsize::new(8).unwrap())
    .queue(
        QueueLimits::new(bulk.clone())
            .per_tenant(NonZeroUsize::new(2).unwrap()) // Jobs pro Tenant, pro Prozess
            .workers(NonZeroUsize::new(4).unwrap()),   // höchstens 4 der 8 Worker
    );

// In einem Handler:
jobs.on(&t).queue(bulk).dispatch(&ImportFile { id }).await?;
```

- Ein Queue-Name hat 1 bis 64 Zeichen: `a-z`, `0-9`, `_`, `-`, `.` und `:`.
- `per_tenant` (Standard 1) begrenzt die Jobs eines Tenants in dieser Queue in
  einem Prozess. `workers` begrenzt die ganze Queue über alle Tenants; ohne
  Angabe darf sie jeden Worker nutzen.
- Ist eine Queue voll, nimmt der Durchgang des Tenants einen Job aus seinen
  anderen Queues. Er wartet nie auf einen Platz, während er einen Worker hält.
- Ein Folge-Job (`ctx.enqueue`) landet in der Queue des Jobs, der ihn anlegt.
- Die Queue ohne Namen führt nie Jobs einer benannten Queue aus. Du kannst in
  eine Queue schicken, die dieser Prozess nicht ausführt: ein anderer Prozess
  tut es. Das Log warnt einmal.

### Limits über alle Prozesse

Mit mehreren Pods zählt `per_tenant` pro Pod. Zwei Limits zählen über alle Pods,
denn sie zählen die laufenden Zeilen in der eigenen `rustango_jobs` des Tenants.
Du brauchst weder Redis noch eine weitere Datenbank.

```rust
use std::num::NonZeroU32;
use rustango::jobs::{Dispatch, JobLimit, JobSink as _, TenantJobs};

// Höchstens 3 Jobs eines Tenants laufen gleichzeitig, über alle Pods und Queues.
let jobs = TenantJobs::new().per_tenant_cluster(NonZeroU32::new(3).unwrap());

// Höchstens 2 Jobs mit diesem Schlüssel laufen gleichzeitig, etwa pro Mailserver.
let limit = JobLimit::new("smtp:mail.example.com", NonZeroU32::new(2).unwrap())?;
jobs.on(&t).enqueue(&SendMail { to }, Dispatch::now().limit(limit)).await?;
```

- Ein Schlüssel gilt für alle Job-Typen und Queues eines Tenants. Jeder
  wartende Job wird an seinem eigenen Maximum gemessen.
- Ein Job mit Limit wird über eine Tabelle mit einer Zeile geholt,
  `rustango_job_gate` (ein *Tor*: nur ein Worker geht gleichzeitig durch).
  `migrate` legt sie in jedem Tenant an, dazu die Spalten `limit_key` und
  `limit_max`. Fehlen sie, wird ein Job mit Limit mit dem Hinweis zur Lösung
  abgelehnt, und Worker führen nie einen Job mit Limit ohne sein Limit aus.
- Ist das Tor belegt, gibt der Worker seinen Platz zurück und versucht es nach
  etwa 50 ms wieder. Ist ein Limit voll, wartet der Tenant 250 ms, dann bis zu
  5 s. Ein Job, der in diesem Prozess endet, weckt ihn früher.
- Ein Job mit Limit, der Platz hat, kommt nach `run_at` dran. Eine lange Reihe
  freier Jobs schiebt ihn also nie ans Ende.
- Mit `reclaim_stuck_after` wird ein Platz, den ein toter Prozess gesperrt
  ließ, in jeder Queue frei, auch in Queues, die dieser Prozess nicht ausführt.
- Kosten: ein Job ohne Limit zahlt nichts extra. Ein Job mit Limit braucht auf
  PostgreSQL etwa 4 Datenbank-Rundreisen statt 1.
- `DatabaseJobQueue` und `InMemoryJobQueue` beachten `Dispatch::limit` auch.
- Ein toter Job mit Limit behält seinen Schlüssel in `rustango_jobs_failed`.

Das Limit hält, sobald jeder Worker auf der Tabelle 0.98 mit denselben
Einstellungen nutzt. Aktualisiere alle Worker, bevor du Limits nutzt. Eine
Lücke: gibt ein Reclaim einen Job frei, dessen Worker in Wahrheit noch lebt
(siehe `reclaim_stuck_after`), kann dieser Job kurz neben einem neuen laufen.

### Ohne den Supervisor

Eine `DatabaseJobQueue` auf dem Pool eines Tenants (`pools.scoped_pool(&org)`)
funktioniert weiterhin, nur für diesen Tenant. Sie behält diesen Pool, so dass
eine geänderte `database_url` oder `TenantPools::invalidate` sie nie erreicht,
und neue Tenants bekommen keine Worker. Nimm lieber `TenantJobs`.

**Was man nicht tun sollte.** Eine Queue auf dem Registry-Pool mit einem
`org_id`-Feld im Payload legt die Jobs aller Tenants in eine gemeinsame
Tabelle und überlässt es jedem `run()`, sich ans Re-Scoping zu erinnern. Ein
einziges vergessenes Re-Scoping ist ein Cross-Tenant-Write.

**Ambienter Kontext: nur Audit-Quelle, Zeitzone und Schema-Alias-Namen.** `InMemoryJobQueue`
erfasst sie bei `dispatch`, der Scheduler bei `every()`, und beide setzen sie
um den Lauf wieder ein. `PgJobQueue` speichert sie in `rustango_jobs.context`;
`ensure_table` fügt die Spalte einer älteren Tabelle hinzu. Ohne die Spalte
laufen Jobs als `AuditSource::System`. Die Alias-Namen sind die tenant-eigenen Datenbanknamen unter [`[tenancy.schema_aliases]`](schema-aliases.md), die Abfragen eines Jobs nutzen sie also. Eine Queue speichert die Namen des Tenants, in dessen Tabelle der Job geht, und die eigenen Namen eines Tenant-Workers gehen gespeicherten vor. Keine Queue trägt eine Session.

Eine Quelle aus dem Tenant-Admin nennt einen Benutzer dieses Tenants. Sie wird
nur bei Schreibvorgängen über den Pool erfasst, den `tenancy::with_tenant` (oder
`for_each_tenant`, oder `t.pool()` eines Tenant-Jobs) für diesen Tenant
übergibt. Andere Schreibvorgänge, auch über einen anderen Pool darin, erfassen
`system`:

```rust
rustango::tenancy::with_tenant(&pools, &org, |pool| async move {
    note.insert(&pool).await
})
.await??;
```

`with_tenant` übergibt den gecachten Pool des Tenants oder einen kleinen
eigenen Pool, der geschlossen wird, wenn die Closure zurückkehrt.

---

## Geplante Sweeps unter Multi-Tenancy

Dasselbe „ein Worker ist kein Request"-Problem trifft auch *zeitbasierte*
Arbeit, und die Sweep-Helfer des Frameworks sind die Stelle, an der es beißt:
`MediaManager::purge_orphans`, `orm::audit::cleanup_older_than` und
`orm::prunable::prune_all` nehmen jeweils **einen Pool**, und jede Tabelle, die sie
anfassen, ist pro Tenant. Ein Pool heißt ein Tenant — und ein Registry-Pool im
Schema-Modus heißt nur `public`, während die Zeilen jedes Tenants anwachsen und
der Sweep trotzdem Erfolg meldet.

Mach den Fan-out mit **`for_each_tenant`**: es löst für jeden aktiven Tenant
dessen eigenen Pool auf und macht weiter, wenn ein Tenant scheitert:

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

Ein kaputter Tenant — rotiertes Credential, nicht erreichbare Datenbank —
landet im Report, statt den Lauf abzubrechen, und kann so die Tenants danach
nicht aushungern. Jeder Tenant bekommt seinen gecachten Pool oder einen kleinen
eigenen, der nach seinem Schritt geschlossen wird, so dass ein Sweep nie einen
Request-Pool verdrängt. Inaktive Orgs werden übersprungen. `purge_orphans` ist der
eine Sweep, der über die Datenbank hinausgreift (er löscht Storage-Objekte),
darum gibt es `purge_orphans_dry_run`: dieselbe Query, löscht nichts — ein Blick
darauf lohnt sich, bevor du das echte Ding verdrahtest.

`TenantJobs` entsperrt hängende Zeilen selbst, leert aber nicht
`rustango_jobs_failed`. Leere sie nach Zeitplan, und entsperre mit eigener
Schwelle, wenn du keine Tenant-Worker betreibst:

```rust
use rustango::jobs::DatabaseJobQueue;
use std::time::Duration;

let sweep = for_each_tenant(&pools, |_org, pool| async move {
    DatabaseJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(600)).await?;
    DatabaseJobQueue::purge_failed_jobs(&pool, Duration::from_secs(30 * 86_400)).await
})
.await?;
```

Wenn du den Sweep so absicherst, dass nur eine Replica ihn ausführt, dann
**scope das Lock pro Tenant**:

```rust
use rustango::cache::CacheScope;

let tenant = TenantSlug::of(&org).expect("a registry org");
let lock = CacheScope::for_tenant(cache.clone(), &tenant).locks();
// Tick every minute; this runs once per UTC day across replicas.
lock.once_per_period("nightly_prune", day, || prune(&org)).await;
```

Ungescoped konkurrieren alle Tenants um dasselbe `lock:nightly_prune`: der
erste Tenant gewinnt, die übrigen werden für die gesamte TTL übersprungen — und
zwar still, denn ein abgelehntes Acquire ist das erwartete Ergebnis, es wird
nichts geloggt. Das ist eine bekannte Lücke.

## Scheduler-Shutdown

`Handle::shutdown().await` stoppt die Task-Schleifen und wartet auf laufende Jobs, bis
zu `Scheduler::shutdown_grace` (Standard 10 s). Jobs, die danach noch laufen, werden
abgebrochen. Es gibt außerdem ihre `once_per_period`-Sperren frei, also awaite es,
bevor `main` zurückkehrt. Ein harter Kill (SIGKILL, OOM) gibt nichts frei: Das Fenster
bleibt, bis seine TTL abläuft.

```rust
let handle = Scheduler::new()
    .shutdown_grace(Duration::from_secs(30))
    // .every(..) tasks
    .start();
// Auf SIGTERM:
handle.shutdown().await;
```

---

## Referenz

**Backends**

| Backend | Verwenden für | Übersteht Neustart? |
|---|---|---|
| `InMemoryJobQueue` | Einzelprozess, Dev, Tests | nein |
| `DatabaseJobQueue` (`PgJobQueue`) | Produktion; Multi-Worker / Multi-Replica | ja (`rustango_jobs`-Tabelle) |

**`JobError`**

| Variante | Wirkung |
|---|---|
| `Retryable(String)` | erneut in die Queue mit exponentiellem Backoff, bis zu `MAX_ATTEMPTS` |
| `Fatal(String)` | Retries überspringen → sofort Dead-Letter |
| `Queue(String)` | interner Queue-Fehler (Serialisierung/Registrierung) |
| `TableMissing { table }` | eine Job-Tabelle fehlt; führe `ensure_table` aus |
| `Store(ExecError)` | das eigene Lesen oder Schreiben der Queue ist fehlgeschlagen |

**Queue-Traits:** `JobRegistry` hat `register::<T>()` und
`register_with::<T, _, _>(handler)`. `JobSink` hat `dispatch(&payload)`,
`dispatch_at(&payload, when)`, `enqueue(&payload, Dispatch)` und `cancel(&id)`.
`JobQueue` ergänzt `start()`, `shutdown()` und `pending_count()` (Jobs, die auf
Aufnahme warten). Importiere den Trait, dessen Methode du aufrufst. `TenantJobs`
ist eine `JobRegistry`, und `TenantJobs::on` liefert einen `JobSink`.
`Job::run_with` bekommt einen `JobCtx` (`id`, `attempt`, `stopping`, `enqueue`, `pool`, und
`tenant` bei Tenant-Workern). `TenantJobs` hat auch `on_tenant_ready`.
Beide Queues haben `on_dead_letter` und `shutdown_grace`.
`DatabaseJobQueue` ergänzt `ensure_table`, `with_workers`, `new`,
`poll_interval`, `heartbeat_interval`, `queue_name`, `reclaim_stuck_after`, `no_reclaim`,
`reclaim_stuck_jobs` und `purge_failed_jobs`. `jobs::inmemory_from_settings(&settings.jobs)` baut eine
`InMemoryJobQueue` mit `[jobs] concurrency` Workern (Standard 4).

**`Job`-Konstanten**

| Konstante | Standard | Was sie tut |
|---|---|---|
| `NAME` | Pflicht | Leitet eine Zeile an ihren Handler. Eindeutig pro Queue. |
| `MAX_ATTEMPTS` | `5` | Ein Lauf plus vier Wiederholungen, dann Dead-Letter. |
| `PAYLOAD` | `PayloadCodec::Plain` | `PayloadCodec::Sealed` verschlüsselt das Payload ([versiegelte Payloads](#die-persistente-queue-produktion)). |

**`Cli`-Hooks**

| Methode | Feature | Was sie tut |
|---|---|---|
| `Cli::jobs(\|init\| ..)` | `jobs` | Baut die Queue der App, sobald der Start die Datenbank migriert hat. Handler bekommen `Extension<Arc<Q>>`. |
| `Cli::scheduler(\|init\| ..)` | `jobs` + `scheduler` | Registriert einen `Scheduler`; gestartet nach der Queue, gestoppt vor ihr. |
| `Cli::mailer(m)` | `email` | Der eine Mailer des Prozesses; sonst baut `[mail] backend` ihn. Handler bekommen `Extension<BoxedMailer>`. |
| `Cli::tenant_jobs(jobs)` | `tenancy` + `jobs-postgres` | Worker für jeden aktiven Tenant ([unten](#jobs-unter-multi-tenancy)). |

`JobsInit` gibt dem Builder `pool()`, `mailer()` (`email`), `settings()`
(`config`) und `tier()`, ein `env::Tier` aus `RUSTANGO_ENV` (`dev`, wenn nicht
gesetzt, `production` gilt als `prod`). Der Builder gibt einen `JobsInitError`
zurück: `Table(ExecError)`, wenn die Job-Tabelle scheitert, oder
`JobsInitError::other(e)` für alles andere; beides stoppt den Start.

| Fehler | Wann |
|---|---|
| `JobsUnderTenancy` | `Cli::jobs` mit `Cli::tenancy()`. |
| `SchedulerUnderTenancy` | `Cli::scheduler` mit `Cli::tenancy()`. |
| `WorkersError::NothingToRun` | `run-workers` ohne registrierte Queue und ohne Scheduler. |
| `WorkersError::NeedsEngineV2` | `run-workers` in einem Engine-v1-Projekt ohne `[migrate] boot = "off"`. |

Ein Mailer, dessen `Mailer::is_process_local()` `true` ist (`ConsoleMailer`,
`InMemoryMailer`), hält Mail im Prozess. Auf dem Prod-Tier lehnt `Cli` ihn ab;
sonst loggt es eine Warnung. Ein eigener Mailer gibt standardmäßig `false` zurück.

---

## Siehe auch

- [Scheduler](manage.md) — für *zeitbasierte* wiederkehrende Arbeit in festem
  Intervall (`Scheduler::every` + `Duration`; keine Cron-Ausdrücke), im Gegensatz zu
  On-Demand-Jobs.
- [Zeitpläne](schedules.md) — eine Zusatz-Crate: Jobs zu festen Zeiten (auch Cron und
  Zeitzonen), ein Start pro Periode auf vielen Servern, im Admin änderbar.
- [E-Mail](email.md) — die kanonische „mach es in einem Job"-Workload.
- [Caching](caching.md) — der andere Weg, Request-Handler schnell zu halten.
- [Signals](orm.md) — Fire-and-Forget-Hooks, die oft einen Job *dispatchen*.
- [Tenancy-Befehle](manage.md#tenancy-befehle) — das Provisionieren der
  Tenants, für die `TenantJobs` Worker betreibt.
