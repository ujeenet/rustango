# Pourquoi Rustango : une comparaison honnête

Rustango est un framework web pour Rust, livré avec tout le nécessaire : déclarez un modèle une fois et vous obtenez un ORM, des migrations, une interface d'administration, une API REST et le multi-tenant. Cette page présente ses points forts, sa place face aux frameworks qu'on choisit habituellement, les chiffres des benchmarks, et les cas où il vaut mieux choisir autre chose.

## En bref

- **Choisissez Rustango** si vous voulez la productivité d'un framework complet avec la vitesse, la sobriété en mémoire et les vérifications à la compilation de Rust, et un seul binaire à déployer.
- **Choisissez autre chose** si votre équipe n'écrit pas en Rust, si vous avez besoin dès aujourd'hui d'un immense écosystème de paquets, ou si vous voulez un framework avec dix ans d'utilisation en production.

## Ce qui est inclus

| Domaine | Rustango |
|---|---|
| ORM | Un modèle, un SQL correct pour PostgreSQL, MySQL 8+ et SQLite ; relations, agrégats, suppression logique |
| Migrations | Générées en comparant vos modèles au dernier instantané, puis appliquées |
| Administration | Une administration générée automatiquement, avec recherche, filtres, journal d'audit et permissions |
| API | ViewSets et serializers pour REST, OpenAPI généré à partir d'eux |
| Authentification | Sessions, JWT, OAuth2 / OIDC, authentification unique, clés d'API, HMAC, TOTP, passkeys |
| Multi-tenant | Un schéma par tenant (PostgreSQL) ou une base par tenant (les trois bases) |
| Tâches de fond | Jobs, tâches planifiées, signaux, e-mail, stockage de fichiers |
| Sécurité | CSRF, limites de débit, limitation des connexions, en-têtes de sécurité, CORS, hôtes autorisés |
| Agents d'IA | Un serveur MCP intégré |
| Outils | Un générateur de projet, des générateurs de code et une seule ligne de commande `manage` |

Tout ce qui dépasse l'ORM est une feature cargo : une API purement JSON se compile entièrement sans l'administration ni les templates.

## Comparaison

| | Rustango | Django | Rails | Laravel | Loco | axum + sqlx |
|---|---|---|---|---|---|---|
| Langage | Rust | Python | Ruby | PHP | Rust | Rust |
| ORM | Intégré | Intégré | Intégré | Intégré | SeaORM | Requêtes à la main |
| Migrations depuis les modèles | Oui, par différence | Oui, par différence | Écrites avec des générateurs | Écrites à la main | Écrites avec des générateurs | À la main |
| Administration | Intégrée | Intégrée | Gems | Paquets (Nova, Filament) | Non | Non |
| Couche d'API REST | Intégrée, avec OpenAPI | Paquet (DRF) | Intégrée (mode API) | Intégrée | Intégrée | À la main |
| Multi-tenant | Intégré | Paquets | Gems | Paquets | Non | À la main |
| Tâches de fond | Intégrées | API Tasks ; worker via un paquet | Intégrées | Intégrées | Intégrées | À la main |
| Erreurs dans les modèles et requêtes | Détectées à la compilation | À l'exécution | À l'exécution | À l'exécution | Détectées à la compilation | Détectées à la compilation |
| Livrable | Un binaire | App + environnement Python | App + environnement Ruby | App + environnement PHP | Un binaire | Un binaire |
| Écosystème | Petit et récent | Immense | Immense | Immense | En croissance | Large (crates Rust) |

Lecture honnête : en fonctionnalités, Rustango joue dans la même catégorie que Django et Rails, sans les dépasser. Il l'emporte sur la vitesse, la mémoire, la sûreté à la compilation et le déploiement ; face aux autres options en Rust, il l'emporte sur tout ce qui est fourni d'office.

## L'ergonomie, côte à côte

Beaucoup d'équipes connaissent surtout Laravel. Cette section place donc du code Laravel 13 à côté du code Rustango pour les mêmes tâches de tous les jours. Le code Laravel vient de la [documentation de Laravel 13](https://laravel.com/docs/13.x). Chaque paire est courte exprès ; les guides en lien donnent la suite. Vous venez de Laravel ? [Vous venez de Laravel](coming-from-laravel.md) associe chaque idée de Laravel à son équivalent Rustango.

### Un modèle et sa migration

**Laravel.** Le modèle et la migration sont deux fichiers. Vous les gardez d'accord à la main, et chaque changement ultérieur est une nouvelle migration que vous écrivez.

```bash
php artisan make:model Post --migration
```

```php
// app/Models/Post.php
#[Fillable(['title', 'body', 'status', 'author_id'])]
class Post extends Model
{
    public function author(): BelongsTo
    {
        return $this->belongsTo(Author::class);
    }
}

// database/migrations/xxxx_create_posts_table.php
Schema::create('posts', function (Blueprint $table) {
    $table->id();
    $table->string('title');
    $table->text('body');
    $table->string('status')->default('draft');
    $table->foreignId('author_id')->constrained();
    $table->timestamps();
});
```

**Rustango.** La struct est le schéma. La migration est générée : Rustango compare les modèles avec le dernier snapshot et écrit la différence.

```rust
use chrono::{DateTime, Utc};
use rustango::sql::ForeignKey;
use rustango::{Auto, Model};

#[derive(Model, Clone, Debug)]
#[rustango(table = "authors", display = "name")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
}

#[derive(Model, Clone, Debug)]
#[rustango(
    table = "posts",
    display = "title",
    admin(list_display = "id, title, status", search_fields = "title, body")
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: String,
    #[rustango(max_length = 20, default = "'draft'")]
    pub status: String,
    pub author: ForeignKey<Author>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

```bash
cargo run -- dbmigrate make    # writes the migration from the models
cargo run -- dbmigrate apply
```

Ajoutez un champ plus tard et relancez `dbmigrate make` : le changement devient la migration suivante. La même struct pilote aussi l'admin (la ligne `admin(...)`), les serializers et l'API plus bas. Voir [Modèles](models.md) et [Migrations](migrations.md).

### Requêtes, relations et chargement anticipé

**Laravel.**

```php
$posts = Post::with('author')
    ->where('status', 'published')
    ->orderBy('created_at', 'desc')
    ->limit(10)
    ->get();

foreach ($posts as $post) {
    echo $post->author->name;
}
```

**Rustango.**

```rust
use rustango::prelude::*;

let posts = Post::objects()
    .where_(Post::status.eq("published"))
    .select_related(Post::author)
    .order_by(Post::created_at.desc())
    .limit(10)
    .fetch(&pool)
    .await?;

for post in &posts {
    // Loaded by the join above: no extra query per row.
    let author = post.author.value().unwrap();
    println!("{} by {}", post.title, author.name);
}
```

Les deux se lisent presque pareil. La différence, c'est le moment où les erreurs apparaissent :

- `Post::status` est une colonne typée. Une faute de frappe, une valeur du mauvais type ou une colonne d'un autre modèle ne compile pas. Dans Laravel, `'stauts'` n'échoue qu'à l'exécution de la requête, sous forme d'erreur de base de données.
- Sans `with('author')`, Laravel charge chaque auteur à sa première utilisation : une requête de plus par ligne. `Model::preventLazyLoading()` en fait une erreur. Dans Rustango, une clé étrangère ne se charge jamais toute seule : `value()` vaut `None` tant que vous ne l'avez pas chargée avec `select_related` ou `.get(&pool)`. Chaque requête est donc visible dans le code.

Voir le [guide de l'ORM](orm.md).

### Corps de requête et validation

**Laravel.** Un Form Request contient les règles, sous forme de chaînes :

```php
// php artisan make:request StorePostRequest
public function rules(): array
{
    return [
        'title' => ['required', 'unique:posts', 'max:255'],
        'body' => ['required'],
    ];
}
```

**Rustango.** Un serializer est une struct typée au-dessus du modèle :

```rust
use rustango::Serializer;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,
    #[serializer(validate = "title_min_3")]
    pub title: String,
    pub body: String,
    pub author: ForeignKey<Author>,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 {
            Err("at least 3 characters".into())
        } else {
            Ok(())
        }
    }
}
```

- Un corps qui ne se lit pas dans la struct, par exemple à cause d'une valeur du mauvais type, est refusé avant que votre code ne s'exécute.
- Les limites viennent du modèle. `max_length = 200` sur `Post::title` est vérifié en entrée, sans ligne de plus.
- Les champs du serializer sont toute la surface d'écriture. Une clé qu'il ne liste pas n'est jamais écrite, et avec `strict_bodies(true)` (section suivante) c'est une erreur.

Les deux frameworks répondent à une vérification échouée par un `422`. Laravel envoie `{"message": …, "errors": {field: [messages]}}` ; Rustango envoie :

```text
422 {"error":"validation_failed","message":"invalid input","status":422,
     "details":{"title":["at least 3 characters"]}}
```

Voir [Serializers](serializers.md).

### Une ressource REST

**Laravel.** Une route, un contrôleur de ressource avec une méthode par action que vous remplissez, et une API resource pour la sortie :

```php
// php artisan make:controller PostController --model=Post --resource --requests
Route::apiResource('posts', PostController::class);

class PostResource extends JsonResource
{
    public function toArray(Request $request): array
    {
        return [
            'id' => $this->id,
            'title' => $this->title,
            'body' => $this->body,
        ];
    }
}
```

**Rustango.** Un ViewSet donne les six endpoints REST (list, retrieve, create, update, partial update, delete) avec filtres, recherche et pagination :

```rust
use rustango::api::viewset::ViewSet;
use rustango::prelude::*;

let posts_api = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body", "author"])
    .serializer::<PostSerializer>()
    .filter_fields(&["status", "author"])
    .search_fields(&["title", "body"])
    .permissions_for_model::<Post>()
    .strict_bodies(true)
    .tenant_router("/api/posts");
```

Avec `strict_bodies(true)`, une clé que l'API n'écrit pas donne un `400` au lieu d'être ignorée en silence :

```text
400 {"error":"bad_request","message":"invalid input","status":400,
     "details":{"titel":["unknown or read-only field"]}}
```

Toutes les erreurs auxquelles le framework répond lui-même ont cette seule forme : 404, 405, 415, 422, 429, CSRF et les contrôles d'authentification. Avec `[errors] format = "problem"`, vous obtenez à la place les problem details de la RFC 7807. Un ViewSet n'accepte que des corps JSON ; tout autre `Content-Type` donne un `415`. `#[derive(ViewSet)]` règle les options courantes sous forme d'attributs. Voir [ViewSets](viewsets.md) et [Conventions d'API](api-conventions.md#un-seul-format-derreur).

### Qui a le droit de faire quoi

**Laravel.** Une classe de policy par modèle, et une vérification sur la route :

```php
// php artisan make:policy PostPolicy --model=Post
class PostPolicy
{
    public function update(User $user, Post $post): bool
    {
        return $user->id === $post->author_id;
    }
}

Route::put('/post/{post}', function (Post $post) {
    // ...
})->can('update', 'post');
```

**Rustango.** Les permissions sont des données. `permissions_for_model::<Post>()` dans le ViewSet ci-dessus demande `posts.view` pour lire, et `posts.add`, `posts.change` et `posts.delete` pour écrire. Les codenames appartiennent à des rôles, et vous donnez les rôles aux utilisateurs dans l'admin ou avec `grant_role_perm` et `assign_role`. Un ViewSet dont les actions d'écriture ne nomment aucun codename refuse de se monter, sauf si vous le marquez `read_only` ou `allow_anonymous`.

Là où Laravel fait mieux : une policy est du code simple à côté du modèle, facile à lire et à tester, et une règle par ligne comme « seul l'auteur peut modifier » tient en une ligne. Dans Rustango, il faut un hook de permission par objet, et les codenames demandent la feature `tenancy`.

### Un job en file d'attente et le planificateur

**Laravel.** Une classe de job, un processus worker que Supervisor maintient en vie, et une entrée cron pour le planificateur :

```php
// php artisan make:job ProcessPodcast
class ProcessPodcast implements ShouldQueue
{
    use Queueable;

    public function __construct(public Podcast $podcast) {}

    public function handle(AudioProcessor $processor): void
    {
        // Process uploaded podcast...
    }
}

ProcessPodcast::dispatch($podcast);

// routes/console.php
Schedule::job(new Heartbeat)->everyFiveMinutes();
```

```bash
php artisan queue:work
* * * * * cd /path-to-your-project && php artisan schedule:run >> /dev/null 2>&1
```

**Rustango.** Un job est une struct, et la file et le planificateur vivent dans le même binaire :

```rust
use rustango::jobs::{DatabaseJobQueue, Job, JobError, JobRegistry};
use rustango::scheduler::Scheduler;
use std::time::Duration;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct WelcomeEmail {
    pub to: String,
}

impl Job for WelcomeEmail {
    const NAME: &'static str = "welcome_email";

    async fn run(&self) -> Result<(), JobError> {
        tracing::info!(to = %self.to, "sending the welcome email");
        Ok(())
    }
}
```

```rust
rustango::manage::Cli::new()
    .jobs(|init| async move {
        let queue = DatabaseJobQueue::with_workers(init.pool().clone(), 4);
        queue.register::<WelcomeEmail>().await;
        Ok(queue)
    })
    .scheduler(|_init| {
        let s = Scheduler::new();
        s.every("cleanup", Duration::from_secs(3600), || async { /* ... */ });
        s
    })
    .run()
    .await
```

Un handler met le job en file en un appel :

```rust
let to = "ada@example.com".to_owned();
queue.dispatch(&WelcomeEmail { to }).await?;
```

`cargo run` sert le HTTP et exécute les workers et le planificateur dans un seul processus. `cargo run -- run-workers` n'exécute que les workers et le planificateur, pour un pod de workers à part. Il n'y a pas d'entrée cron, et un seul processus peut servir le HTTP et exécuter les jobs. La table des jobs fonctionne sur PostgreSQL, MySQL et SQLite. En multi-tenant, `Cli::tenant_jobs` exécute à la place des workers pour chaque tenant.

Là où Laravel fait mieux : son planificateur a des expressions cron et des aides comme `->daily()` ; celui de Rustango n'a que `every(period)`. Laravel peut aussi passer un modèle à un job et le recharger quand le job s'exécute ; la charge d'un job Rustango est le JSON simple que vous y mettez. Voir [Tâches de fond](jobs.md).

### L'admin

**Laravel.** Pas d'admin dans le framework. Vous ajoutez un paquet : [Nova](https://nova.laravel.com) (fait par l'équipe Laravel, payant, à partir de 99 $ pour un projet) ou [Filament](https://filamentphp.com) (open source).

**Rustango.** L'admin est intégré et actif par défaut. La ligne `admin(...)` sur `Post` ci-dessus règle ses colonnes de liste et sa recherche ; l'admin a aussi des filtres, un journal d'audit et des permissions. C'est une feature cargo, donc une API JSON seule le laisse de côté. Nova et Filament sont des produits plus anciens, avec plus de widgets et de thèmes. Voir [Admin](admin.md).

### Multi-tenant

**Laravel.** La documentation du framework n'a pas de chapitre sur le multi-tenant. Les équipes ajoutent un paquet, comme [Tenancy for Laravel](https://tenancyforlaravel.com), qui gère une base partagée ou une base par tenant.

**Rustango.** Le multi-tenant fait partie du framework :

```bash
cargo rustango new shop --template tenant
cargo run -- create-tenant acme                                  # schema mode, on a Postgres registry
cargo run -- create-tenant initech --mode database --database-url "postgres://..."
```

Les modèles sont des tables de tenant, sauf s'ils indiquent `scope = "registry"`. Les migrations s'exécutent pour chaque tenant, `tenant_router` sert le tenant de la requête, et les sessions, les jetons et les caches sont liés au tenant. Le mode schéma demande PostgreSQL ; le mode base de données fonctionne sur les trois bases. Voir [Multi-tenant](tenancy.md).

### Déploiement

**Laravel.** Un serveur avec PHP 8.3 ou plus récent et ses extensions, un serveur web comme Nginx devant PHP-FPM, `php artisan optimize` au déploiement, des workers de file sous Supervisor et l'entrée cron du planificateur. Ou une plateforme gérée comme Laravel Cloud.

**Rustango.** Un seul binaire :

```bash
cargo build --release
./target/release/myapp dbmigrate apply
./target/release/myapp            # HTTP, workers and scheduler
```

Il n'y a ni runtime PHP, ni serveur web, ni gestionnaire de processus pour les workers à installer. Livrez le binaire avec son dossier `migrations/` et ses réglages. Voir [Premiers pas : déployer](getting-started.md#étape-18--déployer-en-production) et [Déployer sur Kubernetes](deploying-kubernetes.md).

### Là où Laravel est devant

- **Écosystème.** Il existe un paquet Laravel pour presque tout. Avec Rustango, vous l'écrirez plus souvent vous-même, ou vous prendrez une crate Rust générale.
- **Pas d'étape de compilation.** Modifiez un fichier PHP et rechargez la page. Rust recompile le binaire : des minutes la première fois, des secondes pour un changement. Rustango n'a pas de rechargement automatique intégré.
- **Documentation et supports d'apprentissage.** La documentation de Laravel est plus grande et plus ancienne, et il existe bien plus de livres, de cours et de réponses en ligne.
- **Starter kits front-end.** Laravel a des starter kits pour React, Vue et Svelte avec Inertia, et un pour Livewire. Rustango rend du HTML avec des templates et ne fournit pas de front-end JavaScript.

## Pourquoi nous le construisons ainsi

Voici les règles derrière la conception. Chacune est une fonction que vous pouvez utiliser aujourd'hui.

1. **Un modèle est la seule source de vérité.** La struct définit la table, la migration, l'admin, les limites du serializer et les champs de l'API. Vous changez un seul endroit, et le reste suit au prochain build et au prochain `dbmigrate make`.
2. **Les erreurs à la compilation.** Les colonnes typées, les clés étrangères typées et les derives font d'une faute de frappe dans un champ, d'un mauvais type de valeur ou d'une colonne d'un autre modèle une erreur de build, pas une erreur en production.
3. **Sûr et strict par défaut.** Dans le doute, refuser. Un ViewSet aux écritures ouvertes ne se monte pas, les corps sont en JSON seulement, `strict_bodies` refuse les clés inconnues, et un `5xx` ne montre pas sa cause au client, sauf si vous l'activez.
4. **Piles incluses, chacune une feature cargo.** L'admin, les jobs, le planificateur, le multi-tenant, OAuth2, S3 et le reste sont fournis, mais chacun est une feature. Vous ne compilez que ce que vous utilisez.
5. **Une seule façon de faire chaque chose.** Un `Pool` pour toutes les bases, un format d'erreur, une ligne de commande `manage`. Là où il existe deux façons (requêtes strictes et souples), le guide dit quand prendre chacune.
6. **Le multi-tenant est une priorité.** Les tenants concernent l'ORM, les migrations, l'admin, les jobs et les caches ; ce n'est pas un paquet posé dessus. Un modèle indique s'il est partagé ou par tenant.
7. **Chaque base par une seule abstraction.** PostgreSQL, MySQL et SQLite passent par le même `sql::Pool` et les mêmes appels à l'ORM. Votre code ne change pas quand la base change ; seul le schéma par tenant demande PostgreSQL.
8. **La vitesse sans SQL écrit à la main.** Des pages construites sur l'ORM sont mesurées face à du sqlx écrit à la main et face à Laravel for Rust, et elles tiennent le rythme : voir les benchmarks ci-dessous.

## Benchmarks

### 0.97.0 face à Laravel for Rust 0.4.0
<!-- measured-version -->

[Laravel for Rust](https://github.com/laravel/rust) est un framework web Rust publié par l'organisation Laravel ; ce n'est pas Laravel en PHP. Les 16 et 17 décembre 2026, nous avons mesuré Rustango 0.97.0 face à Laravel for Rust 0.4.0 sur de petits endpoints JSON, sur PostgreSQL 16, avec 64 connexions, 4 threads workers et un pool de 16 par application (requêtes par seconde, plus c'est haut, mieux c'est) :

| Endpoint | Rustango 0.97.0 | Laravel for Rust 0.4.0 |
|---|--:|--:|
| plaintext | 196 230 | 190 296 |
| json | 193 430 | 194 002 |
| db | 21 311 | 21 343 |
| queries | 1 158 | 1 113 |
| list | 17 200 | 17 492 |
| create | 16 273 | 16 173 |
| session | 7 210 | 6 713 |

Mémoire sous charge : 19–25 Mio pour Rustango 0.97.0, 23–32 Mio pour Laravel for Rust. Sur la plupart des endpoints, les deux sont à égalité dans le bruit de ±3 % ; Rustango est devant sur `session`. La méthode, les endpoints et les chiffres MySQL et SQLite sont dans le [compte rendu des benchmarks](benchmarks.md#0970-face-à-laravel-for-rust-040).

### Le benchmark du blog (0.60.x)

Chaque application servait le même blog : 1 000 articles, 10 000 commentaires, le même HTML vérifié octet par octet, 4 CPU, 16 connexions à la base, 50 connexions simultanées. La méthode complète, les limites et les profils sont dans le [compte rendu des benchmarks](benchmarks.md). Les manches ont été mesurées séparément : chaque tableau reste donc à l'intérieur d'une seule manche.

**Manche 2 : applications compilées** (requêtes par seconde, plus c'est haut, mieux c'est) :

| Application | Index | Détail | Tag | Index, en cache | Mémoire sous charge |
|---|--:|--:|--:|--:|--:|
| Rustango · actix | **17 401** | **27 292** | 7 056 | **231 975** | **6.3 MiB** |
| Rustango · axum | 14 686 | 25 788 | **7 090** | 174 501 | 6.9 MiB |
| axum + sqlx | 14 140 | 22 842 | 6 467 | 198 669 | 7.6 MiB |
| actix + sqlx | 14 408 | 21 630 | 6 628 | 226 887 | 7.2 MiB |
| Rocket | 13 316 | 24 561 | 6 836 | 138 224 | 8.7 MiB |
| Loco | 10 290 | 15 635 | 5 604 | 153 243 | 12.0 MiB |
| Go (net/http + pgx) | 8 741 | 22 607 | 6 386 | 91 839 | 22.8 MiB |

Rustango, avec son ORM, est le plus rapide des huit sur les pages non mises en cache, devant les requêtes écrites à la main sur sqlx.

**Manche 1 : environnements interprétés**, avec Rustango dans la même série de mesures (la 0.60.6, avant les corrections de la manche 2) :

| Application | Index sans cache, req/s | Index en cache, req/s | Mémoire sous charge |
|---|--:|--:|--:|
| Rustango · actix | 6 341 | 200 167 | ~7 MiB |
| Laravel · Octane | 1 098 | 5 884 | 241 MiB |
| Python · gunicorn | 697 | 11 012 | 224 MiB |
| WordPress | 599 | 21 285 | 142 MiB |
| Laravel · php-fpm | 518 | 3 326 | 89 MiB |

## Les limites, honnêtement

- **Go est plus rapide en calcul pur**, de 8 à 17 % sur le test de calcul, et axum avec sqlx seul sert l'index en cache plus vite que Rustango sur axum (198 669 contre 174 501 req/s).
- **Il est jeune.** Version 0.x, avec une large surface encore en train de se stabiliser. Les dernières versions ont ajouté plutôt que retiré, mais lisez le changelog à chaque mise à jour.
- **L'écosystème est petit.** Django, Rails et Laravel ont un paquet pour presque tout ; avec Rustango, vous écrirez plus souvent le code vous-même, ou vous utiliserez une crate Rust générique.
- **Rust demande un apprentissage**, et les temps de compilation sont réels : quelques minutes pour une première compilation, quelques secondes pour une modification.
- **Un schéma par tenant demande PostgreSQL.** Sur MySQL et SQLite, chaque tenant a sa propre base.
- **Les benchmarks ont leurs limites.** Un ordinateur portable, une VM Docker, une charge en lecture rendue côté serveur. Pas d'écritures, pas de connexion, pas de logique métier lourde. Vos chiffres seront différents.

## Pour qui

- Les équipes qui aiment la façon de travailler de Django ou de Rails, mais veulent la vitesse, la sûreté et la sobriété de Rust.
- Les équipes Rust lassées de réassembler l'authentification, l'administration, les migrations et l'API à chaque projet.
- Les produits SaaS multi-tenant qui veulent le multi-tenant dans le framework plutôt que greffé après coup.

## Essayer

```bash
cargo install cargo-rustango
cargo rustango new myapp
cd myapp && cargo run
```

Le [guide de démarrage](getting-started.md) construit pas à pas un blog avec une administration, une API JSON et la connexion. Pour les sites de contenu, [Rustango-CMS](https://cms.rustango.com) est construit par-dessus.
