# Vous venez de Laravel

Vous connaissez Laravel. Cette page associe chaque idée de Laravel à son équivalent Rustango, avec un court exemple. C'est une carte, pas un tutoriel : chaque ligne renvoie au guide qui raconte tout. Pour une comparaison plus longue des modèles, requêtes, validation, REST, jobs et déploiement, lisez [Pourquoi Rustango](why-rustango.md#lergonomie-côte-à-côte).

> **Un terme vous échappe ?** *handler*, *extracteur*, *tenant*, *codename* — voir le [glossaire](glossary.md).

## Table des matières

- [Routes et contrôleurs](#routes-et-contrôleurs)
- [Eloquent et l'ORM](#eloquent-et-lorm)
- [Migrations](#migrations)
- [Artisan](#artisan)
- [Blade et vues](#blade-et-vues)
- [Middleware](#middleware)
- [Validation et formulaires](#validation-et-formulaires)
- [Auth, guards et policies](#auth-guards-et-policies)
- [Files d'attente, jobs et planificateur](#files-dattente-jobs-et-planificateur)
- [Mail, stockage et cache](#mail-stockage-et-cache)
- [Configuration et .env](#configuration-et-env)
- [Tests](#tests)
- [Déploiement](#déploiement)
- [Ce qui fonctionne autrement](#ce-qui-fonctionne-autrement)

---

## Routes et contrôleurs

| Laravel | Rustango |
|---|---|
| `routes/web.php`, `Route::get(...)` | Un `Router` axum avec `.route("/posts/{id}", get(show))` |
| Une méthode de contrôleur | Une fonction async, un *handler*. Ses arguments sont des *extracteurs* (`State`, `Path`, `Json`) |
| `Route::resource('posts', ...)` | Un [`ViewSet`](viewsets.md) pour le JSON, les [vues de gabarits](html-views.md) pour le HTML |
| Routes nommées, `route('post.show', $id)` | `register_url!` et `reverse` ([noms d'URL](urls.md)) |
| `php artisan route:list` | `manage showurls` |

```rust
use axum::{extract::{Path, State}, routing::get, Router};
use rustango::prelude::*;
use rustango::sql::Pool;

async fn show(State(pool): State<Pool>, Path(id): Path<i64>) -> String {
    match Post::find_or_fail(id, &pool).await {
        Ok(post) => post.title,
        Err(_) => "not found".to_owned(),
    }
}

let app = Router::new().route("/posts/{id}", get(show)).with_state(pool);
```

Il n'y a pas de fichier de routes que le framework lit pour vous. Vous construisez le `Router` en Rust et le passez à `Cli::new().api(...)`. Un handler est une fonction ordinaire : vous pouvez l'appeler depuis un test.

## Eloquent et l'ORM

Un modèle est une struct avec `#[derive(Model)]`. La struct est le schéma : pas de liste `$fillable`, pas de tableau `$casts`, car chaque champ a déjà un type Rust. Voir [Modèles](models.md) et le [livre de recettes de l'ORM](orm.md).

Rustango a aussi les raccourcis à la Eloquent. Ils viennent de `use rustango::prelude::*;` (les traits `ModelShortcuts`, `PkShortcuts` et `SoftDeleteShortcuts`) et prennent le pool en dernier argument :

| Laravel | Rustango |
|---|---|
| `Post::all()` | `Post::all(&pool)` |
| `Post::find(1)` | `Post::find(1, &pool)`, un `Option` |
| `Post::findOrFail(1)` | `Post::find_or_fail(1, &pool)` |
| `Post::first()` / `latest('created_at')->first()` | `Post::first(&pool)` / `Post::latest("created_at", &pool)` |
| `Post::count()` / `exists()` | `Post::count(&pool)` / `Post::exists(&pool)` |
| `Post::pluck('title')` | `Post::pluck::<String>("title", &pool)` |
| `Post::paginate(15)` | `Post::paginate(page, 15, &pool)`, les lignes et le total |
| `Post::chunk(100, fn)` | `Post::chunk(100, &pool, \|rows\| async move { Ok(()) })` |
| `$post->increment('views')` | `post.increment("views", 1, &pool)` |
| `$post->replicate()` | `post.replicate()` |
| `$post->fresh()` / `refresh()` | `post.fresh(&pool)` / `post.refresh_from_db(&pool)` |
| `firstOrCreate`, `updateOrCreate` | `get_or_create`, `first_or_create`, `update_or_create` sur une requête |
| `upsert` | `post.upsert_on(&pool)`, `Post::bulk_upsert(..)` |
| `SoftDeletes` | Une colonne `deleted_at` ; `soft_delete`, `restore`, `force_delete`, `with_trashed`, `only_trashed` |
| `DB::transaction(fn)` | `atomic(&pool, ..)` ([Transactions](transactions.md)) |

Les filtres et le chargement anticipé utilisent des colonnes typées :

```rust
let posts = Post::objects()
    .where_(Post::status.eq("published"))
    .select_related(Post::author)
    .order_by(Post::created_at.desc())
    .limit(10)
    .fetch(&pool)
    .await?;
```

Un nom de colonne faux ne compile pas. Une relation ne se charge jamais toute seule : `post.author.value()` vaut `None` tant que vous ne l'avez pas chargée avec `select_related`, donc pas de N+1 caché.

## Migrations

| Laravel | Rustango |
|---|---|
| Un fichier de migration écrit à la main | `manage dbmigrate make` : le fichier est généré à partir de la différence des modèles |
| `php artisan migrate` | `manage dbmigrate apply` (moteur v2) |
| `php artisan migrate:rollback` | `manage dbmigrate down` |
| `php artisan migrate:status` | `manage dbmigrate status` |
| `php artisan db:seed` | `Cli::seed(hook)`, exécuté à chaque démarrage de `runserver` |

Le moteur v2 est le moteur actuel : il écrit la migration à partir de vos modèles, la vérifie et refuse les étapes dangereuses, comme supprimer une table que d'autres tables référencent. Voir [Migrations (moteur v2)](migrations-v2.md). Les anciens verbes `makemigrations` / `migrate` relèvent du moteur v1 ; voir [Migrations](migrations.md) et [Passer au moteur v2](migrations-v2-switch.md).

## Artisan

Votre binaire est la ligne de commande. `Cli::new()...run()` dans `src/main.rs` vous donne `manage <verbe>` :

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new().api(urls::api()).run().await
}
```

| Artisan | Rustango |
|---|---|
| `artisan serve` | `cargo run -- runserver` |
| `artisan make:job`, `make:middleware`, `make:notification`, `make:test` | `manage make:job`, `make:middleware`, `make:notification`, `make:test` |
| `artisan queue:work` / `schedule:work` | `manage run-workers` |
| `artisan route:list` | `manage showurls` |
| `artisan db` | `manage dbshell` |
| `artisan tinker` | Aucun. Écrivez un test ou un petit verbe `manage` |

Tous les verbes sont dans la [référence de `manage`](manage.md).

## Blade et vues

Les gabarits utilisent [Tera](https://keats.github.io/tera/), un moteur de style Jinja : `{{ title }}`, `{% for post in object_list %}`, `{% extends "base.html" %}`. La sortie est échappée quand vous chargez les gabarits avec `html_tera_from_glob`. Les [vues de gabarits](html-views.md) (`ListView`, `DetailView`, `CreateView`, `UpdateView`, `DeleteView`) gèrent la pagination, le filtrage et les formulaires d'un modèle :

```rust
use rustango::templates::views::ListView;
use std::sync::Arc;

let tera = rustango::templates::extensions::html_tera_from_glob("templates/**/*")?;
let app = ListView::for_model(Post::SCHEMA)
    .page_size(20)
    .search_fields(&["title", "body"])
    .allow_anonymous()
    .router("/posts", Arc::new(tera), pool);
```

Dans un gabarit, `{{ url(name='post-detail', id=post.id) }}` remplace l'aide `route()`. Il n'y a ni composants Blade ni directives `@can` ; utilisez une macro Tera ou un include.

## Middleware

Un middleware est une couche tower. Ajoutez-le avec `router.layer(..)`. Pour le code d'application, la forme la plus courte est `from_fn` :

```rust
use axum::{body::Body, http::{HeaderValue, Request}, middleware::{from_fn, Next}, response::Response};

async fn add_app_version(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    resp.headers_mut()
        .insert("X-App-Version", HeaderValue::from_static(env!("CARGO_PKG_VERSION")));
    resp
}

let app = router.layer(from_fn(add_app_version));
```

| Laravel | Rustango |
|---|---|
| Groupes de middleware, `web` / `api` | L'ordre des appels `.layer(..)` ; le dernier ajouté s'exécute en premier |
| `throttle`, `cors`, `TrustHosts`, `VerifyCsrfToken` | Couches intégrées : limite de débit, CORS, validation de l'hôte, CSRF, en-têtes de sécurité |

Voir [Middleware](middleware.md) pour le catalogue et les règles d'ordre.

## Validation et formulaires

| Laravel | Rustango |
|---|---|
| Un Form Request avec `rules()` | Une struct `#[derive(Serializer)]` ; un corps invalide donne un `422` |
| `'title' => 'min:3'` | `#[serializer(validate = "title_min_3")]` appelle une fonction ordinaire |
| `$request->validated()` | La struct désérialisée : elle a déjà les bons types |
| `php artisan make:request` | `manage make:serializer` / `make:form` |

L'[exemple de sérialiseur](why-rustango.md#corps-de-requête-et-validation) montre l'ensemble. Les règles sont du code Rust, pas des chaînes : une faute de frappe dans le nom d'une règle est une erreur de compilation. Voir [Sérialiseurs](serializers.md).

## Auth, guards et policies

| Laravel | Rustango |
|---|---|
| Middleware `auth` | `login_required("/login")`, ou `login_required_or_401()` pour une API |
| Middleware `can:` / `Gate` | `permission_required("/login", "posts.change")`, ou la forme `_or_403` pour une API |
| Une classe Policy | Des codenames de permission qui appartiennent à des rôles ; `permissions_for_model::<Post>()` sur un ViewSet |
| Guards (`session`, `sanctum`) | Sessions, JWT, clés d'API et HMAC : [Sessions](auth-sessions.md), [JWT](auth-jwt.md), [clés d'API](auth-api-keys.md) |

```rust
use axum::{routing::get, Router};
use rustango::auth::decorators::login_required;

let app = Router::new()
    .route("/dashboard", get(dash))
    .layer(login_required("/login"));   // anonymous → 302 /login?next=...
```

Ces gates demandent la fonctionnalité `tenancy`.

Une policy est du code ; un codename est une donnée que vous changez à l'exécution dans l'admin. Une règle par ligne comme « seul l'auteur peut modifier » demande un point d'accroche de permission d'objet. Voir [Décorateurs d'accès](auth-decorators.md) et [Sécurité](security.md).

## Files d'attente, jobs et planificateur

| Laravel | Rustango |
|---|---|
| Une classe de job avec `handle()` | Une struct qui implémente `Job`, avec `async fn run` |
| `PostJob::dispatch($data)` | `queue.dispatch(&WelcomeEmail { to })` |
| `queue:work` sous Supervisor | `manage run-workers`, ou les mêmes workers dans `runserver` |
| `Schedule::call(...)->hourly()` | `Scheduler::new()` et `s.every("name", period, \|\| async { prune().await })` |
| Table des jobs échoués, `tries` | Des nouvelles tentatives avec backoff et un `MAX_ATTEMPTS` par job |

Le job, la file et le planificateur se branchent dans `Cli`, comme dans [Pourquoi Rustango](why-rustango.md#un-job-en-file-dattente-et-le-planificateur). Le planificateur n'a que `every(period)` ; pas d'expressions cron. Voir [Jobs en arrière-plan](jobs.md).

## Mail, stockage et cache

| Laravel | Rustango |
|---|---|
| `Mail::to($u)->send(new Welcome)` | `Email::new().to(..).subject(..).body(..).send(&mailer).await?` |
| `Storage::put($path, $bytes)` | `store.save("avatars/7.png", &bytes).await?` |
| `Storage::url($path)` | `store.url("avatars/7.png")` |
| `Cache::remember($k, $ttl, fn)` | `get_or_set(&*cache, "k", \|\| async { compute().await }, Some(ttl))` |
| `Cache::get` / `put` / `forget` | `cache.get` / `cache.set` / `cache.delete` |

```rust
use rustango::email::Email;

let email = Email::new()
    .to("ada@example.com")
    .from("noreply@example.com")
    .subject("Welcome")
    .body("Thanks for signing up.");
email.send(&mailer).await?;
```

Le backend (par exemple SMTP ou un fichier pour le mail, le disque local ou S3 pour le stockage) est un réglage, pas du code. Voir [E-mail](email.md), [Fichiers](files.md) et [Cache](caching.md).

## Configuration et .env

| Laravel | Rustango |
|---|---|
| `config/*.php` | `config/default.toml`, plus `config/<tier>_settings.toml` pour un palier comme `prod` |
| `.env` et `env('X')` | `.env` chargé au démarrage ; tout réglage peut être posé en `RUSTANGO__SECTION__KEY` |
| `config('mail.host')` | Une struct `Settings` typée, lue une fois au démarrage |

Les secrets restent hors de git : mettez `RUSTANGO__MAIL__SMTP_PASSWORD` dans `.env` ou dans le coffre à secrets de votre hébergeur. Voir [Bien démarrer](getting-started.md) et [Sécurité](security.md).

## Tests

| Laravel | Rustango |
|---|---|
| `$this->get('/ping')->assertOk()` | `client.get("/ping").send().await` et `assert_eq!(res.status, 200)` |
| `RefreshDatabase` / `DatabaseTransactions` | `with_rollback!(&pool, \|tx\| { .. })` : les écritures du test sont annulées |
| Pest / PHPUnit | `cargo test`, ou `cargo nextest run` |

```rust
use rustango::testkit::client::TestClient;

let client = TestClient::new(app());
let res = client.get("/ping").send().await;
assert_eq!(res.status, 200);
```

`TestClient` exécute le routeur dans le même processus, à travers vos vrais middlewares et handlers, sans socket. Voir [Tests](testing.md).

## Déploiement

| Laravel | Rustango |
|---|---|
| PHP, PHP-FPM, Nginx, Composer sur le serveur | Un binaire issu de `cargo build --release` |
| `php artisan optimize` | Rien à préchauffer |
| Supervisor pour les workers de file | Le même binaire : `run-workers` |
| `php artisan down` / `up` | Votre répartiteur de charge ou orchestrateur |

Copiez le binaire, réglez l'environnement, lancez `manage dbmigrate apply`, démarrez. Le même binaire est le serveur web, le worker et la ligne de commande. Voir [Déployer sur Kubernetes](deploying-kubernetes.md).

## Ce qui fonctionne autrement

- **Les types font la vérification.** Un champ a un type Rust, une colonne est une valeur typée, un corps de requête est une struct. Presque tout ce que Laravel vérifie à l'arrivée d'une requête, Rustango le vérifie à la compilation.
- **Des erreurs de compilation, pas d'exécution.** Une mauvaise colonne, un mauvais type d'argument ou un `await` oublié arrête la construction. Le prix est une boucle modifier-lancer plus lente : vous attendez le compilateur, pas un rechargement.
- **Pas de magie à l'exécution.** Pas de facades, pas de `__call`, pas d'événements de modèle qui partent tout seuls, pas de chargement paresseux des relations. Si une requête s'exécute, vous la trouvez dans le code. Enregistrer un modèle n'envoie pas tout seul un signal `post_save` ; c'est vous qui l'envoyez.
- **Passez le pool.** Il n'y a pas de connexion globale à la base. Les requêtes prennent un `&Pool` (ou une transaction) : la base et le tenant visés se voient toujours à l'endroit de l'appel.
- **La multi-location fait partie du framework.** Un schéma ou une base par tenant, des permissions par tenant et des jobs par tenant sont intégrés, pas un paquet. Voir [Multi-tenance](tenancy.md).
- **Là où Laravel est devant.** L'écosystème est bien plus grand, il n'y a pas de `tinker`, et le planificateur est plus simple. Voir [Pourquoi Rustango](why-rustango.md#là-où-laravel-est-devant).
