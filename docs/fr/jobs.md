# Tâches d'arrière-plan

Certains travaux ne devraient pas avoir lieu pendant une requête — envoyer un
e-mail de bienvenue, redimensionner un fichier importé, synchroniser une API
tierce. Le faire en ligne fait attendre l'utilisateur et couple la réponse à un
appel externe instable. Une **tâche d'arrière-plan** déplace ce travail sur une
file : le handler retourne immédiatement, et un pool de workers exécute la tâche
quelques instants plus tard, avec des **nouvelles tentatives automatiques** et
un chemin **dead-letter** pour les échecs — une file de tâches, entièrement
en Rust.

[![Background jobs in Rustango: a handler dispatches a Job onto a queue, worker tasks run it, retryable failures back off and retry, fatal ones go to a dead-letter handler](../img/jobs.png)](../img/jobs.png)

> **Un terme vous est inconnu ?** *file*, *worker*, *nouvelle tentative/backoff*,
> *dead-letter* — voir le [glossaire](glossary.md).

> **Source :** `rustango::jobs` (`Job`, `JobQueue`, `InMemoryJobQueue`,
> `JobError`, `JobDeadLetter`) et `rustango::jobs::DatabaseJobQueue` (la file
> adossée à une table, alias de `pg::PgJobQueue`) — derrière la feature `jobs` ;
> `DatabaseJobQueue` et `make:worker` demandent aussi `jobs-postgres` (toutes
> deux dans `batteries`, pas dans l'ensemble par défaut).
>
> **Version exécutable :** les extraits in-memory, nouvelle tentative et
> dead-letter sont copiés depuis [`jobs_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/jobs_doc.rs)
> (`cargo test -p rustango --test jobs_doc`) ; la file persistante est
> éprouvée en dogfooding sur SQLite par
> [`jobs_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/jobs_sqlite_live.rs)
> (`cargo test -p rustango --features sqlite,jobs-postgres --test jobs_sqlite_live`).

## Table des matières

- [Étape 1 — Définir une tâche](#étape-1--définir-une-tâche)
- [Étape 2 — Démarrer une file](#étape-2--démarrer-une-file)
- [Étape 3 — Dispatcher depuis un handler](#étape-3--dispatcher-depuis-un-handler)
- [Étape 4 — Câbler dans votre application](#étape-4--câbler-dans-votre-application) — l'exemple complet
- [Tâches différées, annulables et uniques](#tâches-différées-annulables-et-uniques)
- [Faire tourner les workers (CLI + production)](#faire-tourner-les-workers-cli--production)
- [Nouvelles tentatives et backoff](#nouvelles-tentatives-et-backoff)
- [Le contexte de la tâche : id, tentative, arrêt](#le-contexte-de-la-tâche--id-tentative-arrêt)
- [Le handler dead-letter](#le-handler-dead-letter)
- [Historique des exécutions](#historique-des-exécutions)
- [La page Jobs dans l'admin](#la-page-jobs-dans-ladmin)
- [La file persistante (production)](#la-file-persistante-production)
- [Qui a lancé ce job ?](#qui-a-lancé-ce-job-)
- [Les tâches en multi-tenancy](#les-tâches-en-multi-tenancy)
- [Les balayages planifiés en multi-tenancy](#les-balayages-planifiés-en-multi-tenancy)
- [Arrêt du scheduler](#arrêt-du-scheduler)
- [Référence](#référence)
- [Voir aussi](#voir-aussi)

---

## Étape 1 — Définir une tâche

Une tâche est une structure sérialisable qui implémente `Job`. La charge utile
est ce qui est mis en file (sérialisé en JSON) ; `run()` est le travail. `NAME`
route une charge utile mise en file vers son handler, il doit donc être unique.

Générez un squelette avec la CLI — `cargo run -- make:job WelcomeEmail` écrit
`src/welcome_email.rs` ; ajoutez `pub mod welcome_email;` à `src/lib.rs` — ou
écrivez-le à la main :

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

`run()` ne reçoit que le payload : ni pool de base de données, ni mailer. Mettez
donc dans le payload ce dont la tâche a besoin, comme l'adresse.
L'[Étape 4](#étape-4--câbler-dans-votre-application) donne un mailer à la tâche,
pour qu'elle puisse vraiment envoyer.

`run()` retourne :

- `Ok(())` — terminé.
- `Err(JobError::Retryable(msg))` — transitoire ; le worker réessaie avec
  backoff.
- `Err(JobError::Fatal(msg))` — permanent ; passe les nouvelles tentatives,
  dead-letter immédiatement.

Surchargez `const MAX_ATTEMPTS: u32 = 3;` sur l'impl pour changer le plafond de
**tentatives totales** — pas de nouvelles tentatives. La valeur par défaut de 5
correspond à une exécution initiale plus quatre reprises ; `MAX_ATTEMPTS = 3`
donne deux reprises. `0` compte comme `1` : la tâche s'exécute une fois.

Un handler qui a besoin d'un état que le payload ne peut pas porter, comme un
mailer, s'enregistre avec `queue.register_with(move |job: WelcomeEmail, _ctx| async move { … })`.
Cette closure s'exécute à la place de `Job::run` et peut garder les valeurs que
vous y déplacez. Les deux files intégrées le prennent en charge. L'Étape 4 en
montre une complète.

`Job` et `JobQueue` utilisent `async fn` natif : écrivez `async fn run(&self)` comme ci-dessus, sans `#[async_trait]` ni dépendance `async-trait`. Seul un trait utilisé en `dyn`, comme un backend d'authentification, a encore besoin de `#[async_trait]`.

---

## Étape 2 — Démarrer une file

Pour un processus unique (et pour le dev et les tests), `InMemoryJobQueue`
exécute les tâches sur des tâches worker tokio — sans base de données.
**Enregistrez chaque type de tâche, puis `start()` les workers** (les tâches ne
sont pas prises en charge tant que vous ne le faites pas) :

```rust
use rustango::jobs::{InMemoryJobQueue, JobQueue, JobRegistry};
use std::sync::Arc;

let queue = Arc::new(InMemoryJobQueue::with_workers(4));   // 4 worker tasks
queue.register::<WelcomeEmail>().await;                    // before start/dispatch
queue.start().await;

// ... app runs ...

queue.shutdown().await;   // on shutdown: drain in-flight jobs, then stop
```

`shutdown()` accorde un délai de grâce aux tâches en cours (`shutdown_grace`,
5 s par défaut), puis les interrompt et les remet en file. Les tâches en file et
les nouvelles tentatives en attente restent en file, et un nouveau `start()` les
reprend.

Les tâches sont **at-least-once** (au moins une fois). Une tâche en cours voit
l'arrêt via [`JobCtx::stopping`](#le-contexte-de-la-tâche--id-tentative-arrêt),
et une tâche interrompue repart du début (la file en base libère sa ligne même
si la tâche venait de se terminer). L'interruption
consomme une tentative. Rendez chaque tâche idempotente.

Conservez le `Arc<InMemoryJobQueue>` dans l'état de votre application pour que
les handlers puissent l'atteindre.

> **In-memory signifie in-memory.** Les tâches en file ou en cours sont
> **perdues au redémarrage**. Pour tout ce que vous ne pouvez pas vous permettre
> de perdre, utilisez la [file persistante](#la-file-persistante-production).

---

## Étape 3 — Dispatcher depuis un handler

Une fois la file en marche, le dispatch tient en un appel — il met en file et
retourne immédiatement, de sorte que la requête n'attend pas le travail :

```rust
queue.dispatch(&WelcomeEmail { to: "ada@example.com".into() }).await?;
```

Un worker la prend en charge et exécute `run()` quelques instants plus tard.
Vérifié de bout en bout : les trois tâches dispatchées s'exécutent toutes sur
les workers.

```rust
for to in ["a@example.com", "b@example.com", "c@example.com"] {
    queue.dispatch(&WelcomeEmail { to: to.into() }).await.unwrap();
}
// → all three WelcomeEmail::run() calls execute on the worker pool
```

---

## Tâches différées, annulables et uniques

`dispatch_at` met une tâche en file pour plus tard et renvoie son `JobId`.
Conservez l'identifiant (`id.to_string()`), et `cancel` retire la tâche tant
qu'un worker ne l'a pas démarrée :

```rust
use rustango::jobs::{Dispatch, JobId, JobSink, UniqueKey};

let when = chrono::Utc::now() + chrono::Duration::days(7);
let id = queue.dispatch_at(&DeleteAccount { user_id: 42 }, when).await?;
account.deletion_job = Some(id.to_string());

// Later, maybe from another process:
let id: JobId = stored.parse()?;
let dropped = queue.cancel(&id).await?;   // false once the job runs or ran
```

`enqueue` accepte toutes les options. Une `UniqueKey` garde une seule tâche d'un
type donné avec cette clé en file ou en cours ; un second dispatch renvoie
`Enqueued::Duplicate` avec l'identifiant de la première tâche et ne met rien en
file :

```rust
let key = UniqueKey::new(format!("delete-account:{}", user.id))?;
let queued = queue
    .enqueue(&DeleteAccount { user_id: user.id }, Dispatch::at(when).unique(key))
    .await?;
let id = queued.id();   // the new job, or the one already queued
```

- `cancel` retire aussi une tâche en attente d'une nouvelle tentative. Il
  n'arrête jamais une tâche en cours d'exécution.
- Une clé fait de 1 à 200 caractères, sans espace au début ni à la fin, et se
  compare exactement (la casse compte) sur tous les backends. Elle est de
  nouveau libre une fois sa tâche terminée, envoyée en dead-letter ou annulée.
- Sur la file en base de données, une clé demande la colonne `unique_key`, que
  `ensure_table` ajoute ; d'ici là, un dispatch unique est refusé.
- Dans un bloc `atomic`, les deux files retiennent la clé dès l'`enqueue` : un
  second dans le bloc renvoie `Duplicate`, et un rollback la libère.

---

## Étape 4 — Câbler dans votre application

Les étapes 1 à 3 assemblées pour l'application de [Bien démarrer](getting-started.md) :
donnez un mailer à la tâche, enregistrez-la **une seule fois au démarrage**,
lancez les workers, passez la file à une route, et drainez à l'arrêt.

D'abord le fichier de la tâche. Il garde la tâche `WelcomeEmail` de l'Étape 1 et
ajoute deux choses : une fonction `register` et une route `/signup`.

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

`mailer` est un `Arc`, donc `&*mailer` passe le mailer qu'il contient.

Ensuite `src/main.rs`. C'est le fichier généré de Bien démarrer, avec la file en
plus. Le scaffolder met le corps dans `run()` ; les lignes vont là. Les lignes
marquées `NEW` sont les ajouts — gardez les lignes de l'admin et des réglages :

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

Essayez avec `cargo run` et, dans un autre terminal :

```bash
curl -X POST http://localhost:8080/signup \
     -H "content-type: application/json" \
     -d '{"email":"ada@example.com"}'
```

La requête répond `201` tout de suite. Avec le backend mail par défaut (la
console), l'e-mail s'affiche dans le terminal du serveur un instant plus tard.

Pour envoyer un `Email` construit dans le handler, vous n'avez pas besoin de votre
propre type de tâche : `rustango::email::jobs::register_email_job` et
`dispatch_email` le font en deux appels. Voir
[L'envoyer en dehors de la requête](email.md#lenvoyer-en-dehors-de-la-requête).

> **Mettez le drainage dans `on_shutdown`, pas après `run()`.** Les versions
> antérieures de cet exemple appelaient `queue.shutdown()` à la ligne *suivant* `run()`, et cette ligne ne
> pouvait jamais s'exécuter : rien ne gérait SIGTERM, donc l'arrêt de
> l'orchestrateur tuait le processus sur-le-champ. `run()` retourne désormais
> sur signal — mais `on_shutdown` reste le bon endroit, car le hook s'exécute
> aussi sur le chemin tenancy et s'ordonne correctement vis-à-vis du drainage
> du serveur.

> **Stockez le type de file concret.** Le trait `JobQueue` n'est **pas
> object-safe** (ses `register`/`dispatch` sont génériques), donc vous ne pouvez
> pas conserver `Arc<dyn JobQueue>` dans l'état — gardez le
> `Arc<InMemoryJobQueue>` concret (ou `Arc<DatabaseJobQueue>`).

### Une tâche qui lit la base de données

`Cli::jobs` construit la file une fois que `runserver` a migré la base, donc une
tâche peut garder le pool du serveur. Le builder reçoit un `JobsInit` : le pool,
l'unique mailer de l'app (`Cli::mailer`, sinon `[mail] backend`), les réglages
et le tier. `Cli` démarre la file, la donne aux handlers en
`Extension<Arc<DatabaseJobQueue>>` et appelle son `shutdown()` après le drain,
avant `on_shutdown` :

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
`Cli::jobs` est pour une app à une seule base : avec `Cli::tenancy()` il est
refusé (`JobsUnderTenancy`), car sa table de tâches serait dans le registre, où
les workers n'écrivent jamais. Pour du travail dans la base de chaque tenant,
utilisez [`Cli::tenant_jobs`](#les-tâches-en-multi-tenancy). Sur le tier prod, un
mailer `console` ou `memory` arrête le démarrage.

---

## Faire tourner les workers (CLI + production)

`start()` spawn les workers en tant que **tâches tokio à l'intérieur du
processus courant**. Ainsi, quand vous lancez votre application avec la CLI —
`cargo run` (qui exécute le serveur) — les workers tournent juste à côté de lui.
Pour la plupart des applications, c'est tout ce dont vous avez besoin : **un seul
processus sert les requêtes *et* draine la file** ; il n'y a pas de commande
worker distincte.

```bash
cargo run                 # starts the server AND the in-process workers
cargo run -- make:job WelcomeEmail   # scaffold a new job type
```

### `run-workers`, le même binaire sans HTTP

Un binaire qui enregistre sa file avec `Cli::jobs` (ou `Cli::tenant_jobs` avec
`Cli::tenancy()`) et, sans tenancy, son planificateur avec `Cli::scheduler` peut
lancer seulement ceux-ci :

```bash
cargo run -- run-workers
```

Il ne migre jamais : il attend que la base (sous
tenancy, le registre et chaque tenant) ait chaque migration de ce binaire, puis
démarre la file et le planificateur, sans ouvrir de port, sauf si vous demandez des [sondes](#sondes-pour-run-workers). Il faut un projet en
moteur v2 ; en moteur v1, ou pour ne pas attendre, posez `[migrate] boot = "off"`.
`[migrate] database_url` sert à l'attente comme au démarrage. Les hooks `seed` et
`before_serve` ne s'exécutent pas. Il journalise `workers running` chaque minute
sur `rustango::workers`. Il n'écrit rien dans le registre : les vérifications de
démarrage qu'il lance ne font que lire.

Sur SIGTERM il arrête le planificateur, puis la ou les files (les tâches en cours
finissent dans le délai d'arrêt de la file), puis lance `on_shutdown`. Sans file
ni planificateur enregistrés, il sort en erreur. `runserver` démarre aussi le
planificateur sauf s'il reçoit `--no-scheduler` ; donnez donc l'option aux pods web
quand les workers tournent ailleurs :

```rust
Cli::new()
    .jobs(|init| async move { /* construire la file */ })
    .scheduler(|init| {
        let s = Scheduler::new();
        s.every("sweep", Duration::from_secs(300), || async { /* .. */ });
        s
    })
```

`Cli::scheduler` est refusé avec `Cli::tenancy()` (`SchedulerUnderTenancy`) : son
pool serait celui du registre. Le `every` du planificateur compte depuis le
démarrage de chaque processus ; lancez donc un seul pod `run-workers` pour lui, ou
protégez la tâche avec `once_per_period`. Avec la tenancy, lancez votre propre
boucle dans [`Cli::tenant_tasks`](tenancy.md#pools-des-tenants-dans-une-tâche-de-fond),
qui reçoit le pool de chaque tenant.

#### Sondes pour `run-workers`

Une *sonde* est une petite question HTTP que Kubernetes pose sans cesse à votre
pod : « es-tu vivant ? » et « es-tu prêt ? ». Un worker n'a pas de serveur web :
par défaut, rien ne répond. Donnez-lui une adresse, et il répond à ces deux
questions, et à rien d'autre :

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

| Chemin | Réponse |
|---|---|
| `/health` | 200 dès le démarrage du processus, même pendant une longue attente des migrations. 503 quand la boucle principale de `run-workers`, ou en multi-tenant la boucle qui distribue les jobs des tenants, n'a pas bougé depuis 30 secondes. Kubernetes redémarre alors le pod. |
| `/ready` | 503 pendant l'attente des migrations et pendant l'arrêt. 200 quand les workers tournent et que la base répond (en tenancy : le registre). |

`/health` surveille le processus, pas vos tâches : une tâche lente ne la fait pas
échouer, une base en panne non plus. Un redémarrage ne réparerait pas cela.

L'adresse vient de `--probe-addr`, puis de la variable `RUSTANGO_PROBE_ADDR`,
puis de `probe_addr` sous `[workers]` dans le fichier de réglages. Si le port est
pris, le processus s'arrête tout de suite et le dit. Les réponses contiennent
seulement un statut, sans noms ni erreurs. Gardez quand même ce port à
l'intérieur de votre cluster.

### Un processus worker dédié (production)

À l'échelle, vous voulez souvent des workers **séparés** de la couche web — pour
qu'un pic de trafic ne puisse pas affamer les tâches, et que vous mettiez à
l'échelle chacun indépendamment. Avec la [file
persistante](#la-file-persistante-production), chaque processus tire de la même
table `rustango_jobs`, donc lancez simplement un second binaire, sans serveur,
qui construit la file, la démarre, et bloque jusqu'à un signal.
`cargo run -- make:worker Worker` écrit un squelette. Ici le worker ouvre son
propre pool, donc sa closure `register_with` peut garder le pool et le mailer. La
tâche lit le modèle `Post` de Bien démarrer :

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

Déployez-le comme son propre conteneur/service et mettez-le à l'échelle sur **N
réplicas** — ils tirent tous de la table partagée en toute sécurité. Le
processus web n'a alors besoin que de `dispatch`, mais doit `register` chaque type de job qu'il envoie (sans `start()`), ou construire sa file avec `.allow_unregistered_dispatch()` ; un dispatch non enregistré est refusé. Une file démarrée libère elle-même les lignes d'un worker crashé (voir
[Récupérer les workers crashés](#la-file-persistante-production)).

Deux files différentes sur une même table (par exemple un mailer et un
générateur de rapports, avec leurs propres handlers) prennent les tâches l'une
de l'autre. Donnez à chacune son propre nom avec `.queue_name("mailer")` côté
dispatch et côté worker : une file nommée n'exécute que ses tâches, une file
sans nom que les tâches sans nom. Les workers antérieurs à `queue_name`
l'ignorent et exécutent aussi les tâches nommées : arrêtez-les avant de
dispatcher sur une file nommée.

---

## Nouvelles tentatives et backoff

Une tâche qui retourne `Retryable` est remise en file avec un **backoff
exponentiel** (1s, 2s, 4s, 8s, …, plafonné à 1024s) jusqu'à épuisement des
`MAX_ATTEMPTS` tentatives totales. Utilisez-le pour les échecs transitoires — un
timeout, une API rate-limitée, un deadlock :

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

Le test sous-jacent dispatche une tâche qui échoue une fois puis réussit, et
affirme qu'elle **s'est exécutée plus d'une fois et a fini par réussir** — la
nouvelle tentative a bien lieu.

Pour changer l'attente de toutes les tâches d'un type, surchargez
`fn retry_backoff(failed_attempt: u32) -> Duration` dans l'impl
(`failed_attempt` vaut 0 après la première exécution). Pour fixer le plafond ou
l'attente depuis le payload, surchargez `fn max_attempts(&self) -> u32` ou
`fn retry_delay(&self, failed_attempt: u32) -> Duration` ; par défaut ils
renvoient `MAX_ATTEMPTS` et `retry_backoff`. Le plafond est lu au dispatch.
`jobs::exponential_backoff(base, failed_attempt)` est la courbe par défaut avec
votre propre base : `base`, doublée à chaque échec, plafonnée à `base · 1024`.

---

## Le contexte de la tâche : id, tentative, arrêt

Les deux files appellent `Job::run_with(&self, ctx: &JobCtx)`. Par défaut, il
appelle `run()` : les tâches qui n'implémentent que `run` fonctionnent sans
changement. Surchargez-le pour lire :

- `ctx.id()` — l'id de la tâche, le même à chaque nouvelle tentative. Unique dans sa file seulement.
- `ctx.idempotency_key(scope)` — l'id sous votre portée, pour un système externe.
- `ctx.attempt()` — 1 à la première exécution, 2 à la première nouvelle tentative.
- `ctx.stopping()` / `ctx.is_stopping()` — la file s'arrête ; terminez dans le
  délai `shutdown_grace`, sinon l'exécution est interrompue et remise en file.
  Sur la file en base, ils se déclenchent aussi quand l'exécution a perdu son bail
  (`ctx.lease_lost()`) : un autre worker a pris la ligne, arrêtez-vous tôt, car
  le résultat de cette exécution est ignoré.

Utilisez `idempotency_key` comme clé vue par un système externe, pour qu'un débit
relancé ne soit pas débité deux fois. L'id de la file en base est l'id de la ligne
plus son heure de mise en file : une table recréée ne le répète pas. Les tenants
qui ont leur propre table de tâches repartent tout de même de la ligne 1 ; passez
une portée qui distingue les tables, comme le slug du tenant :

```rust
use rustango::jobs::{Job, JobCtx, JobError};

impl Job for ChargeCard {
    const NAME: &'static str = "charge_card";

    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("ChargeCard runs through run_with".into()))
    }

    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        let key = ctx.idempotency_key(&self.tenant);   // la même clé à chaque nouvelle tentative
        stripe_charge(self.order_id, self.cents, &key)
            .await
            .map_err(|e| JobError::Retryable(e.to_string()))
    }
}
```

Un handler passé à `register_with` reçoit le payload et le `JobCtx` :
`register_with(|job: T, ctx: JobCtx| async move { … })`.

### Une tâche qui en lance une autre

Parfois une tâche se termine et une deuxième doit commencer, comme un coureur qui
passe le relais. La deuxième est une *tâche de suite*. Mettez-la en file avec
`ctx.enqueue` :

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

- La tâche de suite va dans la file d'où vient cette tâche. Sur le worker d'un
  tenant, elle va au même tenant. Vous n'avez pas à transporter la file.
- Cela marche avec toutes les files fournies. Un type de tâche sans handler dans
  cette file est refusé avec une erreur.
- `ctx.pool()` est la base de données de cette file (sur le worker d'un tenant,
  celle du tenant). C'est un `Option` : la file en mémoire n'a pas de base de
  données, et là c'est `None`.
- Dans un bloc `atomic` sur `ctx.pool()` (une transaction : tout est enregistré, ou
  rien) la tâche de suite est enregistrée avec vos autres écritures. Aucun worker ne
  la voit avant le commit. Le bloc a besoin de sa propre copie du contexte : appelez
  d'abord `ctx.clone()`.

---

## Le handler dead-letter

Quand une tâche épuise ses nouvelles tentatives — ou retourne `Fatal`
immédiatement — elle est remise au callback **dead-letter** au lieu de
disparaître. Enregistrez-en un (avant `start`) pour journaliser, alerter, ou
persister l'échec :

```rust
queue
    .on_dead_letter(|dl| async move {
        // dl: JobDeadLetter { name, payload, attempts, error, tenant }
        tracing::error!(job = dl.name, attempts = dl.attempts, error = %dl.error,
                        "job dead-lettered");
    })
    .await;
```

Une erreur `Fatal` passe les nouvelles tentatives et atterrit ici dès la
première tentative :

```rust
async fn run(&self) -> Result<(), JobError> {
    Err(JobError::Fatal("unprocessable payload".into()))   // → dead-letter now
}
```

Le test confirme que le callback se déclenche exactement une fois pour une tâche
`Fatal`, avec le `name` et l'`error` de la tâche intacts.

Sur la file en base, une tâche morte passe d'abord dans `rustango_jobs_failed`
(nom, payload, tentatives, erreur, contexte, nom de file et clé d'unicité), puis le
callback s'exécute. Un callback qui panique ou manque ne fait rien perdre. Le callback
s'exécute au plus une fois : un crash entre le déplacement et le callback le saute,
considérez donc la table, et non le callback, comme le registre. Supprimez les
anciennes lignes selon un calendrier :

```rust
DatabaseJobQueue::purge_failed_jobs(&pool, Duration::from_secs(30 * 86_400)).await?;
```

`migrate` crée les deux tables, comme `ensure_table`. Une file refuse de dispatcher ou d'exécuter des tâches
(`JobError::TableMissing`) tant que les deux tables n'existent pas : une migration
écrite à la main en a donc aussi besoin (types Postgres ; MySQL utilise `JSON` /
`DATETIME(6)` / `VARCHAR(255)`, SQLite `TEXT`) :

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

## Historique des exécutions

L'historique des exécutions (quand une tâche a tourné, combien de temps, avec quel
résultat) n'est décrit qu'en anglais pour l'instant : [Run history](https://github.com/ujeenet/rustango/blob/main/docs/jobs.md#run-history-when-did-it-run-and-how-long).

---

## La page Jobs dans l'admin

L'admin a une page pour les tâches de fond. Ouvre `/admin/__jobs` (le préfixe
de ton admin, puis `/__jobs`). Un **job** est une tâche pour un worker, par
exemple « envoie cet e-mail ». La page montre les jobs de la base que cet admin
utilise : la base de l'app, ou la base du tenant dans un admin de tenant.

La page a trois onglets, un par **état** (où en est un job) :

| Onglet | Ce que ça veut dire |
|---|---|
| Dead | Il a échoué pour de bon. Il ne repart plus tout seul. |
| Waiting | Le job attend un worker. Un job qui a échoué et va réessayer attend aussi ici, avec sa dernière erreur. |
| Running | Un worker l'a en ce moment. Le badge « out of attempts » dit qu'il n'a plus d'essais. |

Dead est le premier onglet : c'est pour ça qu'on ouvre la page. Clique sur un
id pour voir les détails : type, file, essais, heures, le worker qui le tient
et l'erreur complète.

Tu peux filtrer par type de job et par file. Un filtre doit correspondre
exactement. Sur une grande table, un filtre regarde les 2 000 jobs les plus
récents de l'onglet. La page te prévient s'il peut y en avoir d'autres, et
« next » continue.

### Ce que tu peux faire

| Bouton | Quand | Ce qui se passe |
|---|---|---|
| Retry | Un job mort | Il attend à nouveau, **avec le même id**, et il est dû tout de suite. Il retrouve ses essais : un job avec `MAX_ATTEMPTS = 5` a 5 passages de plus. |
| Cancel | Un job qui attend | Il est retiré et ne tournera pas. Un job déjà lancé ne peut pas être annulé. |
| Delete | Un job mort, ou un vivant sans essais qu'aucun worker ne fait tourner | La ligne est retirée pour de bon. |

Retry garde le nombre d'essais. Dans le job, `ctx.attempt()` continue de
monter : un job mort après 1 passage voit `2` à son premier retry. Un passage
qu'un worker a perdu peut encore tourner ailleurs, et un retry ne l'arrête pas.
**Rends les handlers idempotents** : deux passages doivent être sans danger. Si
ton job écrit dans un autre système, prends l'id du job et l'essai comme clé de
cette écriture.

Un worker du même processus lance un retry tout de suite. Un worker d'un autre
processus le trouve à sa prochaine vérification (pour un worker de tenant,
jusqu'à `idle_poll_max`, 5 minutes par défaut).

Certains retry sont refusés, et la page dit pourquoi :

- Un autre job qui attend tient la même clé unique. La page donne un lien vers lui.
- La ligne morte est très ancienne et n'a pas d'heure de mise en file. Lance un nouveau job.
- Il manque à la table des jobs une colonne dont le job a besoin. Lance `migrate`, puis réessaie.

### Qui peut faire quoi

Quatre permissions (codenames) gardent la page. Un superutilisateur les a toutes.

| Codename | Te permet de |
|---|---|
| `rustango_jobs.view` | Voir la page, les erreurs et les tailles |
| `rustango_jobs.view_payload` | Voir l'entrée d'un job (son payload) |
| `rustango_jobs.manage` | Retry et cancel |
| `rustango_jobs.delete` | Delete |

```rust
// Cet utilisateur regarde et fait retry, mais ne supprime pas.
let admin = rustango::admin::Builder::new(pool)
    .with_user_perms(["rustango_jobs.view".to_owned(), "rustango_jobs.manage".to_owned()])
    .build();
```

Les comptes staff de l'admin ne peuvent avoir que `view` et `manage`. Un admin
en lecture seule (`.read_only(["rustango_jobs"])` ou `.read_only_all()`)
montre la page sans boutons. La liste de tables de l'admin (`show_only`) ne
cache pas cette page : ce sont les codenames qui décident. `migrate` ajoute les
quatre codenames à chaque tenant.

Le chemin `__jobs` appartient à cette page. Un modèle dont la table s'appelle
`__jobs` arrête la construction de l'admin avec une erreur claire. Renomme
cette table.

### Ce que la page ne montre jamais

- Un payload **scellé** (un job avec `PayloadCodec::Sealed`) n'est jamais
  ouvert. La page montre seulement « sealed », l'id de la clé et la taille.
- Un payload normal demande `view_payload`. Sans lui, tu vois seulement sa taille.
- Du contexte du job, seul « queued by » est montré.

Chaque action écrit une entrée dans le journal d'audit (« Activity »). Elle
garde le type, la file, les essais et les tailles, plus la longueur et un hash
de l'erreur. Jamais le texte de l'erreur ni le payload : une erreur peut citer
des données personnelles, et le journal d'audit vit plus longtemps.

### Les jobs qui doivent rester

Un type de job peut demander que la page ne l'annule ni ne le supprime. Retry
marche quand même. Le crate schedules le fait pour son job d'horloge :

```rust
rustango::inventory::submit! { rustango::jobs::ProtectedJob::new("app:clock") }
```

La page montre seulement la file en base (`DatabaseJobQueue`, `TenantJobs`).
La file en mémoire vit dans un seul processus : aucune page ne peut la montrer.

---

## La file persistante (production)

`InMemoryJobQueue` est mono-processus et oublie tout au redémarrage. Pour de
vrais déploiements — plusieurs workers, plusieurs réplicas, des tâches qui
doivent survivre à un crash — utilisez **`DatabaseJobQueue`** (le même type que
`PgJobQueue`). Les tâches vivent dans une table `rustango_jobs` ; les workers
réservent une ligne dans une transaction (`FOR UPDATE SKIP LOCKED` sur PostgreSQL
et MySQL, un seul `UPDATE … RETURNING` sur SQLite), donc c'est sûr entre
processus. Elle est **tri-dialecte** (PostgreSQL, MySQL,
SQLite). Les définitions `Job` de l'étape 1 sont inchangées.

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

**Les payloads sont du JSON simple sauf si la tâche est scellée.** `rustango_jobs`
et `rustango_jobs_failed` gardent le payload d'une tâche simple tel que vous
l'avez passé. Pour une tâche qui porte un secret, comme un lien de
réinitialisation, scellez-la :

```rust,ignore
use rustango::jobs::{Job, JobError, PayloadCodec};

impl Job for SendReset {
    const NAME: &'static str = "send_reset";
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    async fn run(&self) -> Result<(), JobError> { /* ... */ Ok(()) }
}
```

Un payload scellé est stocké comme `{"$rustango_sealed":1,"kid":"…","ct":"…"}`,
chiffré sous `RUSTANGO_SECRET_KEY` et lié au `NAME` de la tâche, au nom de sa
file et, sur les workers de tenant, à l'org id du tenant. `kid` est un id à sens
unique de la clé, jamais la clé. La tâche e-mail du framework est scellée.

- Le dispatch échoue quand la clé n'est pas définie, ou fait moins de 32 octets en
  prod. En prod, démarrer une file avec une tâche scellée et une telle clé échoue
  (`PgJobQueue::start` panique, `TenantJobs::start` renvoie une erreur) ; hors prod
  une erreur est journalisée. `check --deploy` le signale.
- Une ligne déplacée vers un autre type de tâche, une autre file ou un autre
  tenant, ou modifiée, échoue avec `Fatal("sealed payload failed authentication")`
  et part en dead-letter.
- Une ligne sous une clé que le worker n'a pas (un autre pod en pleine rotation)
  est réessayée, pas exécutée, pour qu'un worker qui a cette clé la prenne.
- L'id de ligne n'est pas lié : quelqu'un qui peut écrire dans la table peut
  copier une ligne scellée et la faire exécuter à nouveau. Sceller cache le
  payload ; cela n'empêche pas les rejeux.
- Les lignes de `PgJobQueue` ne sont liées à aucun tenant. Pour une file par
  tenant, utilisez `TenantJobs`.
- Une ligne simple pour une tâche scellée (mise en file par une version plus
  ancienne) n'est jamais exécutée : elle est réessayée, pour qu'un worker de
  cette version puisse encore la prendre, et après `MAX_ATTEMPTS` elle part en dead-letter.
- `last_error` contient un texte fixe, jamais le payload, et `on_dead_letter`
  reçoit `{"$rustango_sealed":1}`. Les lignes mortes restent scellées.
- Le nom de la tâche et la clé unique restent en clair. La file en mémoire garde
  les payloads en mémoire et ne les scelle pas.
- Sceller demande la feature `email` ; une tâche scellée ne compile pas dans un
  build sans elle.
- Cela fonctionne de la même façon sur PostgreSQL, MySQL et SQLite.

Après une rotation de clé, posez l'ancienne clé dans
`RUSTANGO_SECRET_KEY_PREVIOUS` pour que les workers ouvrent encore les anciennes
lignes, puis lancez `manage reseal-jobs --apply` (tenancy : `reseal-jobs` ou
`reseal-tenant-secrets` couvre le registre et chaque tenant). `check --deploy`
avertit tant que des lignes ont besoin de l'ancienne clé.

**Dispatcher dans une transaction.** Dans un bloc `atomic` sur le pool propre
de la file, `dispatch` rejoint le bloc : la tâche est annulée avec lui, et aucun
worker ne se réveille avant le commit. Ne gardez pas le `TxGuard` du bloc
pendant l'appel.

**Une tâche que ce processus ne connaît pas.** Pendant un déploiement, un ancien
worker peut tomber sur une tâche que seule la nouvelle version possède. Il la remet
aussitôt en place, et la tâche ne perd aucune tentative. Ensuite le worker laisse ce
type de tâche tranquille, pour qu'un worker qui a le handler le prenne. Le journal
nomme chaque type de ce genre une seule fois. Si vous enregistrez le handler plus
tard, ce worker reprend ce type.

**Récupérer les workers crashés.** Si un worker meurt en cours de tâche, la
ligne reste verrouillée jusqu'à ce qu'un balayage la libère. Une file démarrée
balaie son propre pool au `start`, puis toutes les `min(seuil, 60s)`, et déverrouille
les lignes verrouillées depuis plus de 5 minutes ; le seuil est relevé à au moins
trois heartbeats. Changez-le avec
`.reclaim_stuck_after(Duration::from_secs(600))`, ou désactivez le balayage avec
`.no_reclaim()` et balayez vous-même :

```rust
// e.g. from a scheduled task every few minutes:
let reclaimed = DatabaseJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(300)).await?;
```

Les tâches s'exécutent au moins une fois : une tâche récupérée s'exécute de nouveau,
donc indexez les écritures propres de la tâche sur `(ctx.id(), ctx.attempt())`. Une
file ne balaie que ses propres lignes (son `queue_name`, ou les lignes sans nom pour
une file sans nom) : des files de noms différents sur une même table ne libèrent donc
pas les tâches des autres. Les files sans nom partagent les lignes sans nom, donc des
files sans nom dans plusieurs processus ont besoin du même `heartbeat_interval`.
`reclaim_stuck_jobs` balaie les lignes de toutes les files.

Une tâche en cours rafraîchit son verrou toutes les `heartbeat_interval` (10 s
par défaut) : gardez donc le seuil bien au-dessus. Les heures de verrou viennent
de l'horloge de la base, donc des hôtes aux horloges décalées s'accordent.
`reclaim_stuck_jobs` ne connaît pas le heartbeat et ne relève donc pas son
seuil ; `Duration::ZERO` libère tous les verrous.

**Une tâche vivante récupérée peut tourner sur deux workers à la fois.** Si un
heartbeat se bloque (pool épuisé, long verrou d'écriture SQLite), un balayage
libère une tâche encore en cours, et un autre worker la démarre. Les écritures
de la première exécution sur la ligne sont ignorées, mais pas ses effets
externes. Passez `ctx.idempotency_key(..)` aux systèmes externes et utilisez
`(ctx.id(), ctx.attempt())` comme jeton de fencing : la tentative augmente à
chaque prise en charge. Chaque prise en charge
consomme une tentative, donc une tâche qui fait planter son worker passe en
dead-letter une fois ses `MAX_ATTEMPTS` exécutions épuisées. Une tâche qui
panique est un échec `Retryable` ; le worker continue de tourner.

Le flux dispatch-and-run et `reclaim_stuck_jobs` sont tous deux éprouvés en
dogfooding contre SQLite dans `jobs_sqlite_live.rs`.

---

## Qui a lancé ce job ?

Une tâche de fond n'a pas de requête autour d'elle. Sans aide, une ligne d'audit écrite par un job dirait `system`, et « qui a supprimé ce client ? » n'aurait pas de réponse. Les files transportent donc avec le job un petit instantané de la requête : qui l'a déclenché (la source d'audit), le décalage de fuseau horaire et les noms de schéma du tenant. `InMemoryJobQueue` le prend au `dispatch`, le `Scheduler` à `every()`, et la file Postgres le stocke dans la colonne `context` de `rustango_jobs`.

Une transaction, un jeton CSRF ou une étiquette de log ne sont jamais copiés : ils appartiennent à une seule requête. Pour votre propre `tokio::spawn`, portez l'instantané à la main :

```rust
use rustango::core::task_context::TaskContext;

let ctx = TaskContext::capture(); // still on the request here
tokio::spawn(ctx.install(async move {
    // audit rows written here name the person who started the request
}));
```

---

## Les tâches en multi-tenancy

Les tâches de chaque tenant vivent dans sa propre `rustango_jobs` (sa base, ou
son schéma Postgres) et s'exécutent sur son propre pool. **`TenantJobs`** fait
tourner les workers de chaque tenant actif sous un budget par processus. Un
tenant créé ou réactivé plus tard obtient des workers sans redémarrage, et les
tâches d'un tenant désactivé attendent qu'il soit de nouveau actif.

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

`tenant_jobs` démarre les workers une fois la flotte migrée, et les arrête
après le drain du serveur, avant `on_shutdown`. `server::Builder::tenant_jobs`
fait de même sans `Cli`. Un binaire qui ne fait que des workers les démarre
lui-même :

```rust
let running = jobs.start(pools.clone()).await?;   // pools: Arc<TenantPools<_>>
// ... until SIGTERM:
running.shutdown().await;   // one grace period for every tenant
```

**Dispatch.** Un handler prend `Extension<TenantJobs>` et dispatche sur son
tenant :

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

`on` prend un `Tenant`, un `TenantScope` ou le `JobTenant` d'une tâche en
cours. Le tenant est celui que le résolveur ou le worker a lié, jamais un champ
que vous pouvez modifier. Dans un bloc `atomic` sur le pool du tenant, la tâche
rejoint le bloc, et le worker se réveille après le commit. Le code qui tient un
`Org`, comme une tâche planifiée, utilise `jobs.for_org(&org, &pools).await?`,
qui refuse un `Org` non lu depuis le registre.

**Dans une tâche.** `ctx.tenant()` nomme le tenant et son pool, et `ctx.enqueue`
met en file une tâche de suite pour le même tenant :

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

Les écritures par `t.pool()` enregistrent la source d'audit du tenant et
utilisent ses noms d'alias de schéma, comme dans `with_tenant`.
`JobDeadLetter::tenant` nomme le tenant d'une tâche morte. Les deux portent
l'id du registre avec le slug, si bien qu'un tenant purgé et un nouveau au même
slug se distinguent.

### Une première tâche pour chaque tenant

`on_tenant_ready` lance votre fonction (un *hook*) dès que les tables de tâches d'un
tenant sont prêtes. C'est le moment de mettre en file la première tâche d'un tenant.
Un tenant créé plus tard la reçoit aussi, sans redémarrage :

```rust
use rustango::jobs::{Dispatch, UniqueKey};

jobs.on_tenant_ready(|ready| async move {
    // The key keeps it at one waiting job, however often the hook runs.
    let once = Dispatch::now().unique(UniqueKey::new("nightly-report")?);
    ready.enqueue(&NightlyReport, once).await?;
    Ok(())
});
```

Pensez à la réception d'un hôtel : chaque nouveau client y passe, même celui qui
arrive à minuit. Les règles :

- Posez-le avant `start`. Plusieurs hooks tournent dans l'ordre où vous les avez
  ajoutés.
- Il peut tourner plusieurs fois pour un tenant : dans chaque processus, après un
  redémarrage, et quand un tenant revient ou change de base de données. Faites en
  sorte que la deuxième fois ne gêne pas, comme la clé unique ci-dessus.
- S'il renvoie une erreur, panique ou dure plus de 10 secondes, le journal le dit et
  il tourne de nouveau : après 1 seconde, puis 2, 4, et ainsi de suite jusqu'à 5
  minutes. Les tâches du tenant tournent entre les essais, et les autres tenants
  n'attendent jamais.
- Il reçoit le pool du tenant, `ready.pool()`, jamais celui du registre. Gardez-le
  court et mettez en file une tâche pour un long travail.

### Comment les workers trouvent les tenants

- Un tenant inactif est sondé par une simple lecture, sur son pool en cache ou
  sur un petit pool à lui (2 connexions au plus, fermé après la sonde). Un
  tenant qui a du travail passe sur son pool en cache. Une sonde n'évince
  jamais un pool de requêtes et ne crée jamais de fichier SQLite.
- L'attente entre deux sondes d'un tenant inactif double de 1 s jusqu'à
  `idle_poll_max` (5 minutes par défaut), avec ±10 % de gigue (un petit
  décalage au hasard, pour ne pas lire tous les tenants au même moment). Une tâche
  différée n'a pas de gigue : son tenant est sondé à l'heure exacte de la tâche.
- Un dispatch par `on` ou `for_org` dans ce processus réveille son tenant tout
  de suite. Un tenant occupé exécute une tranche (8 tâches ou 250 ms), puis
  repasse en fin de file.
- La liste des orgs est relue quand ce processus écrit `rustango_orgs`, quand
  l'empreinte du registre bouge (toutes les `RUSTANGO_HOST_GEN_CHECK_SECS`, 5 s
  par défaut), et au moins toutes les 10 s (30 s sans sondage), si bien qu'une
  `database_url` ou un schéma modifié atteint aussi les workers.

| Tâche dispatchée par | Prise après |
|---|---|
| ce processus (`on`, `for_org`) | tout de suite |
| un autre processus, tenant occupé | la tranche en cours |
| un autre processus, tenant inactif | jusqu'à `idle_poll_max` |
| n'importe qui, avec `dispatch_at(when)` | `when` |

`idle_poll_max` est le compromis : une attente plus courte trouve plus tôt les
tâches des autres processus, au prix d'une lecture par tenant inactif et par
attente. Avec 1 000 tenants et la valeur par défaut, cela fait environ 3
lectures par seconde au total.

### Tenants retirés ou cassés

- Un tenant désactivé, supprimé ou mis en maintenance par une migration
  échouée s'arrête : ses tâches en cours reçoivent le signal d'arrêt et
  `shutdown_grace`, puis sont interrompues et rendues sur le pool où elles
  tournaient. Ses tâches en file attendent et tournent quand il redevient actif.
- Un tenant sans tables de tâches est revérifié avec backoff (5 s à 5 minutes).
  Un tenant en schéma n'utilise jamais les tables de tâches de `public`.
- Un tenant dont le login ne peut pas utiliser ses tables de tâches, ou dont le
  rôle de schéma n'a pas ses droits, est journalisé avec le correctif,
  `ensure-tenant-roles --tenant <slug>`. Les workers ne créent jamais un rôle
  eux-mêmes.
- Un tenant qui n'arrive pas à se connecter recule de 1 s à 5 minutes. Chaque
  étape prend 5 s au plus, si bien qu'un tenant cassé ne bloque jamais les
  autres.
- Pour retirer un tenant : désactivez-le, attendez 10 s (30 s sans sondage de
  l'empreinte) plus `shutdown_grace`, puis purgez son stockage. Les workers ne
  recréent jamais le stockage d'un tenant.

### Dimensionnement

- `workers` (8 par défaut) plafonne les tâches simultanées dans ce processus,
  tous tenants confondus. `per_tenant` (1 par défaut) plafonne un tenant par
  processus ; avec P processus, un tenant exécute jusqu'à P × `per_tenant`
  tâches.
- Un tenant qui exécute des tâches tient son pool en cache : gardez
  `max_cached_database_pools` (ou `max_cached_scoped_pools`) au moins à
  `workers` plus les tenants que vos requêtes utilisent en même temps.
- La sonde d'un tenant hors cache résout son URL : mettez en cache un résolveur
  de secrets qui appelle un coffre.
- Les lignes verrouillées plus longtemps que `reclaim_stuck_after` (5 minutes
  par défaut, au moins le délai d'acquisition du pool plus trois heartbeats)
  sont déverrouillées quand leur tenant est sondé. Les workers n'écrivent rien
  dans le registre.
- Les sondes tournent sur 4 places à elles, à part des `workers` : un tenant
  qui ne répond pas ne tient jamais la place d'une tâche.
- Un arrêt prend au plus `shutdown_grace`, plus une demi-seconde pour rendre
  les tâches interrompues.

### Files nommées

Chaque tenant a une file sans nom. Tu peux en ajouter, par exemple une file
`bulk` pour les gros imports, pour que le travail lent ne bloque jamais les
e-mails rapides. Pense aux caisses du supermarché : un chariot plein à une
caisse n'arrête pas la caisse rapide.

```rust
use std::num::NonZeroUsize;
use rustango::jobs::{JobSink as _, QueueLimits, QueueName, TenantJobs};

let bulk = QueueName::new("bulk")?;
let jobs = TenantJobs::new()
    .workers(NonZeroUsize::new(8).unwrap())
    .queue(
        QueueLimits::new(bulk.clone())
            .per_tenant(NonZeroUsize::new(2).unwrap()) // jobs par tenant, par processus
            .workers(NonZeroUsize::new(4).unwrap()),   // au plus 4 des 8 workers
    );

// Dans un handler :
jobs.on(&t).queue(bulk).dispatch(&ImportFile { id }).await?;
```

- Un nom de file a 1 à 64 caractères : `a-z`, `0-9`, `_`, `-`, `.` et `:`.
- `per_tenant` (1 par défaut) limite les jobs d'un tenant dans cette file dans
  un processus. `workers` limite toute la file sur tous les tenants ; par défaut
  elle peut utiliser tous les workers.
- Quand une file est pleine, le tour du tenant prend un job dans ses autres
  files. Il n'attend jamais une place pendant qu'il tient un worker.
- Un job de suite (`ctx.enqueue`) va dans la file du job qui l'a créé.
- La file sans nom n'exécute jamais les jobs d'une file nommée. Tu peux envoyer
  dans une file que ce processus n'exécute pas : un autre processus l'exécute.
  Le log prévient une fois.

### Limites sur tous les processus

Avec plusieurs pods, `per_tenant` compte par pod. Deux limites comptent sur tous
les pods, car elles comptent les lignes en cours dans la propre `rustango_jobs`
du tenant. Pas besoin de Redis ni d'une autre base.

```rust
use std::num::NonZeroU32;
use rustango::jobs::{Dispatch, JobLimit, JobSink as _, TenantJobs};

// Au plus 3 jobs d'un tenant à la fois, sur tous les pods et toutes les files.
let jobs = TenantJobs::new().per_tenant_cluster(NonZeroU32::new(3).unwrap());

// Au plus 2 jobs avec cette clé à la fois, par exemple par serveur mail.
let limit = JobLimit::new("smtp:mail.example.com", NonZeroU32::new(2).unwrap())?;
jobs.on(&t).enqueue(&SendMail { to }, Dispatch::now().limit(limit)).await?;
```

- Une clé couvre tous les types de jobs et toutes les files d'un tenant. Chaque
  job en attente est comparé à son propre maximum.
- Un job limité est pris à travers une table d'une ligne, `rustango_job_gate`
  (une *porte* : un seul worker passe à la fois). `migrate` la crée dans chaque
  tenant, avec les colonnes `limit_key` et `limit_max`. Sans elles, un envoi
  limité est refusé avec la solution, et les workers n'exécutent jamais un job
  limité sans sa limite.
- Si la porte est occupée, le worker rend sa place et réessaie après environ
  50 ms. Si une limite est pleine, le tenant attend 250 ms, puis jusqu'à 5 s.
  Un job qui se termine dans ce processus le réveille plus tôt.
- Un job limité qui a de la place passe à son tour selon `run_at`. Une longue
  file de jobs libres ne le renvoie donc jamais à la fin.
- Avec `reclaim_stuck_after`, une place qu'un processus mort a laissée
  verrouillée est libérée dans toutes les files, même celles que ce processus
  n'exécute pas.
- Coût : un job sans limite ne paie rien de plus. Un job limité demande environ
  4 allers-retours vers la base sur PostgreSQL au lieu de 1.
- `DatabaseJobQueue` et `InMemoryJobQueue` respectent aussi `Dispatch::limit`.
- Un job mort limité garde sa clé dans `rustango_jobs_failed`.

La limite tient dès que chaque worker sur la table utilise 0.98 avec les mêmes
réglages. Mets à jour tous les workers avant d'utiliser les limites. Un trou :
quand un reclaim libère un job dont le worker est en fait encore vivant (voir
`reclaim_stuck_after`), ce job peut tourner un instant à côté d'un nouveau.

### Sans le superviseur

Une `DatabaseJobQueue` sur le pool d'un tenant (`pools.scoped_pool(&org)`)
fonctionne toujours, pour ce tenant seulement. Elle garde ce pool : une
`database_url` modifiée ou `TenantPools::invalidate` ne l'atteint jamais, et les
nouveaux tenants n'ont pas de workers. Préférez `TenantJobs`.

**Ce qu'il ne faut pas faire.** Une seule file sur le pool du registre avec un
champ `org_id` dans le payload met les tâches de tous les tenants dans une table
partagée, et laisse chaque `run()` se souvenir de re-cadrer. Un seul re-cadrage
oublié est une écriture inter-tenant.

**Contexte ambiant : source d'audit, fuseau horaire et noms d'alias de schéma seulement.**
`InMemoryJobQueue` les capture au `dispatch` et le scheduler à `every()`, et
les réinstalle autour de l'exécution. `PgJobQueue` les stocke dans
`rustango_jobs.context` ; `ensure_table` ajoute la colonne à une table
plus ancienne. Sans la colonne, les tâches tournent en `AuditSource::System`.
Les noms d'alias sont les noms de base propres au tenant sous [`[tenancy.schema_aliases]`](schema-aliases.md), donc les requêtes d'une tâche les utilisent. Une file stocke les noms du tenant dont la table reçoit la tâche, et les noms propres d'un worker de tenant passent avant ceux stockés. Aucune file ne porte de session.

Une source posée par l'admin du tenant nomme un utilisateur de ce tenant : elle
n'est enregistrée que sur les écritures faites par le pool que
`tenancy::with_tenant` (ou `for_each_tenant`, ou le `t.pool()` d'une tâche de
tenant) fournit pour ce tenant. Les autres écritures, y compris par un autre
pool à l'intérieur, enregistrent `system` :

```rust
rustango::tenancy::with_tenant(&pools, &org, |pool| async move {
    note.insert(&pool).await
})
.await??;
```

`with_tenant` fournit le pool en cache du tenant, ou un petit pool à lui fermé
au retour de la closure.

---

## Les balayages planifiés en multi-tenancy

Le même problème — « un worker n'est pas une requête » — frappe le travail
*basé sur le temps*, et les helpers de balayage du framework sont l'endroit où
ça mord : `MediaManager::purge_orphans`, `orm::audit::cleanup_older_than` et
`orm::prunable::prune_all` prennent chacun **un seul pool**, et chaque table qu'ils
touchent est par tenant. Un pool veut dire un tenant — et un pool du registry en
mode schéma veut dire seulement `public`, pendant que les lignes de chaque
tenant s'accumulent et que le balayage annonce quand même une réussite.

Faites le fan-out avec **`for_each_tenant`**, qui résout le pool propre à
chaque tenant actif et continue quand l'un échoue :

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

Un tenant cassé — identifiant tourné, base injoignable — est consigné dans le
rapport au lieu d'interrompre le run, et ne peut donc pas priver les tenants
suivants. Chaque tenant reçoit son pool en cache, ou un petit pool à lui fermé
après son étape, si bien qu'un balayage n'évince jamais un pool de requêtes.
Les orgs inactives sont ignorées. `purge_orphans` est le seul
balayage qui sort de la base (il supprime des objets de stockage), d'où
`purge_orphans_dry_run` : la même requête, sans rien supprimer — à regarder
avant de câbler le vrai balayage.

`TenantJobs` déverrouille lui-même les lignes bloquées, mais ne purge pas
`rustango_jobs_failed`. Purgez selon un planning, et déverrouillez avec votre
propre seuil si vous ne faites pas tourner de workers de tenant :

```rust
use rustango::jobs::DatabaseJobQueue;
use std::time::Duration;

let sweep = for_each_tenant(&pools, |_org, pool| async move {
    DatabaseJobQueue::reclaim_stuck_jobs(&pool, Duration::from_secs(600)).await?;
    DatabaseJobQueue::purge_failed_jobs(&pool, Duration::from_secs(30 * 86_400)).await
})
.await?;
```

Si vous protégez le balayage pour qu'une seule réplique l'exécute, **cadrez le
verrou par tenant** :

```rust
use rustango::cache::CacheScope;

let tenant = TenantSlug::of(&org).expect("a registry org");
let lock = CacheScope::for_tenant(cache.clone(), &tenant).locks();
// Tick every minute; this runs once per UTC day across replicas.
lock.once_per_period("nightly_prune", day, || prune(&org)).await;
```

Non cadré, tous les tenants se disputent un unique `lock:nightly_prune` : le
premier gagne et les autres sont ignorés pendant toute la TTL, en silence — un
acquire refusé est le résultat attendu, donc rien n'est journalisé. C'est une lacune connue.

## Arrêt du scheduler

`Handle::shutdown().await` arrête les boucles de tâches et attend les jobs en cours,
jusqu'à `Scheduler::shutdown_grace` (10 s par défaut). Les jobs encore en cours après
ce délai sont annulés. Il libère aussi leurs verrous `once_per_period` : attendez-le
donc avant que `main` ne retourne. Un kill brutal (SIGKILL, OOM) ne libère rien : la
fenêtre reste jusqu'à la fin de son TTL.

```rust
let handle = Scheduler::new()
    .shutdown_grace(Duration::from_secs(30))
    // .every(..) tasks
    .start();
// Sur SIGTERM :
handle.shutdown().await;
```

---

## Référence

**Backends**

| Backend | À utiliser pour | Survit au redémarrage ? |
|---|---|---|
| `InMemoryJobQueue` | processus unique, dev, tests | non |
| `DatabaseJobQueue` (`PgJobQueue`) | production ; multi-worker / multi-réplica | oui (table `rustango_jobs`) |

**`JobError`**

| Variante | Effet |
|---|---|
| `Retryable(String)` | remise en file avec backoff exponentiel, jusqu'à `MAX_ATTEMPTS` |
| `Fatal(String)` | passe les nouvelles tentatives → dead-letter immédiatement |
| `Queue(String)` | erreur de file interne (sérialisation/enregistrement) |
| `TableMissing { table }` | une table de tâches manque ; lancez `ensure_table` |
| `Store(ExecError)` | la lecture ou l'écriture propre de la file a échoué |

**Traits de file :** `JobRegistry` a `register::<T>()` et
`register_with::<T, _, _>(handler)`. `JobSink` a `dispatch(&payload)`,
`dispatch_at(&payload, when)`, `enqueue(&payload, Dispatch)` et `cancel(&id)`.
`JobQueue` ajoute `start()`, `shutdown()` et `pending_count()` (tâches en
attente de prise en charge). Importez le trait dont vous appelez la méthode.
`TenantJobs` est un `JobRegistry`, et `TenantJobs::on` rend un `JobSink`.
`Job::run_with` reçoit un `JobCtx` (`id`, `attempt`, `stopping`, `enqueue`, `pool`, et `tenant` sur
les workers de tenant). `TenantJobs` a aussi `on_tenant_ready`. Les deux files ont `on_dead_letter` et
`shutdown_grace`. `DatabaseJobQueue` ajoute `ensure_table`,
`with_workers`, `new`, `poll_interval`, `heartbeat_interval`,
`queue_name`, `reclaim_stuck_after`, `no_reclaim`,
`reclaim_stuck_jobs` et `purge_failed_jobs`.
`jobs::inmemory_from_settings(&settings.jobs)` construit une `InMemoryJobQueue`
avec `[jobs] concurrency` workers (4 par défaut).

**Constantes de `Job`**

| Constante | Défaut | Ce qu'elle fait |
|---|---|---|
| `NAME` | obligatoire | Envoie une ligne à son handler. Unique par file. |
| `MAX_ATTEMPTS` | `5` | Une exécution plus quatre réessais, puis dead-letter. |
| `PAYLOAD` | `PayloadCodec::Plain` | `PayloadCodec::Sealed` chiffre le payload ([payloads scellés](#la-file-persistante-production)). |

**Hooks de `Cli`**

| Méthode | Feature | Ce qu'elle fait |
|---|---|---|
| `Cli::jobs(\|init\| ..)` | `jobs` | Construit la file de l'app une fois que le démarrage a migré la base. Les handlers reçoivent `Extension<Arc<Q>>`. |
| `Cli::scheduler(\|init\| ..)` | `jobs` + `scheduler` | Enregistre un `Scheduler` ; démarré après la file, arrêté avant elle. |
| `Cli::mailer(m)` | `email` | L'unique mailer du processus ; sinon `[mail] backend` le construit. Les handlers reçoivent `Extension<BoxedMailer>`. |
| `Cli::tenant_jobs(jobs)` | `tenancy` + `jobs-postgres` | Des workers pour chaque tenant actif ([plus bas](#les-tâches-en-multi-tenancy)). |

`JobsInit` donne au builder `pool()`, `mailer()` (`email`), `settings()`
(`config`) et `tier()`, un `env::Tier` lu dans `RUSTANGO_ENV` (`dev` s'il n'est
pas défini, `production` lu comme `prod`). Le builder renvoie un
`JobsInitError` : `Table(ExecError)` quand la table des tâches échoue, ou
`JobsInitError::other(e)` pour tout le reste ; les deux arrêtent le démarrage.

| Erreur | Quand |
|---|---|
| `JobsUnderTenancy` | `Cli::jobs` avec `Cli::tenancy()`. |
| `SchedulerUnderTenancy` | `Cli::scheduler` avec `Cli::tenancy()`. |
| `WorkersError::NothingToRun` | `run-workers` sans file ni planificateur enregistrés. |
| `WorkersError::NeedsEngineV2` | `run-workers` sur un projet en moteur v1 sans `[migrate] boot = "off"`. |

Un mailer dont `Mailer::is_process_local()` vaut `true` (`ConsoleMailer`,
`InMemoryMailer`) garde le courrier dans le processus. Sur le tier prod, `Cli` le
refuse ; ailleurs il journalise un avertissement. Un mailer que vous écrivez
renvoie `false` par défaut.

---

## Voir aussi

- [Planificateur](manage.md) — pour le travail récurrent *basé sur le temps*
  à intervalle fixe (`Scheduler::every` + `Duration` ; pas d'expressions cron), par
  opposition aux tâches à la demande.
- [Planifications](schedules.md) — une crate complémentaire : des tâches à heures fixes (cron et
  fuseaux horaires aussi), un départ par période sur plusieurs serveurs, modifiables dans l'admin.
- [E-mail](email.md) — la charge de travail canonique du « faites-le dans une
  tâche ».
- [Mise en cache](caching.md) — l'autre manière de garder les handlers de
  requêtes rapides.
- [Signals](orm.md) — des hooks fire-and-forget qui *dispatchent* souvent une
  tâche.
- [Commandes de tenancy](manage.md#commandes-de-tenancy) — le provisionnement des
  tenants pour lesquels `TenantJobs` fait tourner des workers.
