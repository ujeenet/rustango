# ViewSets — API REST CRUD

> **Vidéo de démo :** [Une API REST en 9 minutes](https://www.youtube.com/watch?v=hYv0H3bJNDs) (en anglais) : un modèle, un serializer et un ViewSet, une création en lot, filtres, recherche, tri et pages, mises à jour partielles, erreurs JSON, et écritures protégées par un jeton signé.

Un ViewSet transforme un modèle en une ressource REST complète — des endpoints pour **lister,
créer, lire, mettre à jour et supprimer** des enregistrements — à partir d'une seule déclaration. Vous
décrivez le modèle et le contrat souhaité ; le routage, la pagination et la
sérialisation sont fournis par le framework.

> **Nouveau dans les API REST ?** Ce guide suppose que vous savez ce qu'est un *endpoint*, un *verbe
> HTTP* (GET / POST / …) et une *requête et réponse JSON*. Si l'un de ces concepts
> est flou, le [glossaire](glossary.md#les-bases-des-api-web) en fait un tour d'horizon de cinq minutes —
> lisez-le d'abord, puis revenez ici.

Associez un ViewSet à un [sérialiseur](serializers.md) — la pièce qui façonne votre
JSON — et il protège **les deux directions** à la fois : le sérialiseur formate chaque
**réponse** (renommer, masquer, calculer ou imbriquer des champs) *et* régit chaque
**requête** (il valide les données entrantes et ignore silencieusement les champs qu'un client
ne devrait pas être autorisé à définir). Les entrées rejetées reviennent dans une forme facile à lire —
un objet JSON indexé par nom de champ. Tout fonctionne de la même manière sur PostgreSQL,
MySQL et SQLite.

Ce guide est avant tout un tutoriel : nous **construisons une API REST de blog complète** de bout en bout —
échafaudage, modèles, un sérialiseur, le ViewSet, les six endpoints CRUD, la validation
des entrées, le filtrage/la recherche/la pagination, et les tests — puis le reste de la page
est une référence pour chaque réglage.

[![Un ViewSet Rustango branché sur un sérialiseur : un seul bloc #[viewset(serializer = …)] fournit une sortie JSON typée et une entrée validée sur les six routes CRUD](../img/viewsets.png)](../img/viewsets.png)

> **Source :** `rustango::api::viewset` (`ViewSet`, `#[derive(ViewSet)]`, les
> options `#[viewset(...)]` + le builder `for_model`) — conditionné à `admin` **ou** `tenancy`. À l'intérieur, `.serializer::<S>()` exige `serializer`, `tenant_router()` / `OwnedBy` exigent `tenancy`, et l'action QUERY exige `admin`.
>
> **Version exécutable :** le blog construit ici reflète l'exemple testé et compilable
> [`getting_started_blog`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/getting_started_blog)
> (ses `Post` / `PostSerializer` / `PostViewSet`), et chaque comportement est
> verrouillé par les propres tests live du framework — `crates/rustango/tests/viewset_*.rs`
> (notamment `viewset_serializer_render_sqlite_live` et
> `viewset_serializer_input_sqlite_live`).

---

## Table des matières
- [Vues API vs vues HTML](#vues-api-vs-vues-html) — du JSON pour les clients, ou des pages HTML ?
- [Construire une API REST de blog](#construire-une-api-rest-de-blog) — la présentation complète
- [Le mariage du sérialiseur : entrée + sortie](#le-mariage-du-sérialiseur--entrée--sortie)
- [Les deux façons de définir un ViewSet](#les-deux-façons-de-définir-un-viewset)
- [Les endpoints CRUD](#les-endpoints-crud) · [Choisir lesquels exposer](#choisir-quelles-opérations-exposer)
- [Référence `#[viewset(...)]`](#référence-de-lattribut-viewset) · [Référence du builder](#référence-du-builder)
- [Filtrage, recherche & tri](#filtrage-recherche-et-tri) · [Pagination](#pagination)
- [Validation](#validation) · [Permissions & throttling](#permissions-et-throttling) · [Actions personnalisées](#actions-personnalisées-au-delà-du-crud)
- [Montage](#montage) · [Backends](#prise-en-charge-des-backends)

---

## Vues API vs vues HTML

Avant le tutoriel, une bifurcation. **Rustango** a deux façons de transformer un
modèle en endpoints, et un ViewSet est l'une d'elles :

- Un **ViewSet** (ce guide) est une **vue API** — il parle **JSON**, pour les
  frameworks frontend, les applications mobiles et les autres services.
- Une **vue template** ([vues HTML](html-views.md)) est une **vue HTML** — elle
  rend des **pages côté serveur** via Tera, pour les navigateurs et les sites
  rendus côté serveur.

Le même modèle en dessous ; ce qui diffère, c'est ce qui en ressort et qui appelle.

| | **Vue API** — ViewSet (ici) | **Vue HTML** — [vues template](html-views.md) |
|---|---|---|
| Module | `rustango::api::viewset` | `rustango::templates::views` |
| Renvoie | **des données JSON** | une **page HTML rendue côté serveur** |
| Conçue pour | les SPA, le mobile, les autres services | les navigateurs, les sites rendus côté serveur, le CRUD de type admin |
| Un « create » | `POST` JSON → `201` + l'objet | `POST` d'un formulaire → redirection `303` (Post/Redirect/Get) |
| Sur entrée invalide | `400` [`ApiError`](#formes-de-réponse-en-erreur) ; erreurs du sérialiseur `422`, champs dans `details` | re-rendu du formulaire avec les erreurs affichées |
| Un « list » est | une enveloppe JSON paginée | une boucle sur les lignes dans votre template |
| Généralement authentifiée par | tokens / JWT / clés d'API | cookies de session |

Choisissez par ressource — et vous pouvez monter **les deux sur le même modèle** (une API JSON
publique *et* des pages CRUD internes). Le reste de ce guide concerne le côté JSON/API ; pour
le côté HTML, voir [Vues HTML — pages rendues côté serveur](html-views.md).

---

## Construire une API REST de blog

Nous allons construire un blog avec deux modèles — `Author` et `Post` — et exposer `Post` comme
une ressource REST à `/api/posts` dont la forme JSON et la validation sont pilotées par un
sérialiseur. À la fin, vous pourrez faire un `curl` sur chaque verbe CRUD et observer le sérialiseur
façonner la sortie et rejeter les entrées invalides.

Cette présentation suppose un projet créé avec `cargo rustango new myblog`
(voir [Prise en main](getting-started.md) pour la configuration du projet et de la base de données).
Chaque étape est une commande ou un fichier réel.

### Étape 1 — Créer l'app blog

Les apps sont des modules de fonctionnalités autonomes :

```bash
cargo run -- startapp blog
```

Cela écrit `src/blog/{mod,models,views,urls,tests}.rs` et branche le module
dans `src/lib.rs` + l'agrégateur `urls::api()`.

### Étape 2 — Définir les modèles

`src/blog/models.rs` — un `Author` et un `Post` (une clé étrangère les relie) :

```rust
use rustango::{Auto, Model};
use chrono::{DateTime, Utc};

#[derive(Model, Clone, Debug)]
#[rustango(table = "authors", display = "name")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 120)]
    pub name: String,
    #[rustango(max_length = 200)]
    pub email: String,
}

#[derive(Model, Clone, Debug)]
#[rustango(table = "posts", display = "title", index("status, published_at"))]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,

    #[rustango(max_length = 200)]
    pub title: String,

    pub body: String,

    #[rustango(max_length = 20, default = "'draft'")]
    pub status: String,                       // draft | published | archived

    #[rustango(fk = "authors", on = "id")]
    pub author_id: i64,

    #[rustango(auto_now_add)]
    pub published_at: Auto<DateTime<Utc>>,
}
```

### Étape 3 — Migrer

Générez et appliquez la migration (moteur v2 ; un projet MariaDB sur le moteur v1 lance `makemigrations` + `migrate`) :

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
```

### Étape 4 — Échafauder le sérialiseur

Le sérialiseur définit le contrat requête/réponse de l'API.
Générez le squelette :

```bash
cargo run -- make:serializer PostSerializer --model Post
```

Puis complétez-le. Celui-ci exerce toute la surface entrée+sortie — un renommage,
un champ calculé en lecture seule, un champ serveur en lecture seule, et un validateur de champ :

```rust
// src/blog/post_serializer.rs
use rustango::{Auto, Serializer};
use chrono::{DateTime, Utc};
use crate::blog::models::Post;

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostSerializer {
    pub id: Auto<i64>,

    #[serializer(validate = "title_min_3")]   // input: reject titles < 3 chars
    pub title: String,

    #[serializer(source = "body")]            // JSON key `content`, column `body`
    pub content: String,

    pub status: String,
    pub author_id: i64,

    #[serializer(method = "summary")]         // output: computed, never written
    pub summary: String,

    #[serializer(read_only)]                  // output: shown, ignored on write
    pub published_at: Auto<DateTime<Utc>>,
}

impl PostSerializer {
    fn title_min_3(t: &String) -> Result<(), String> {
        if t.chars().count() < 3 {
            Err("title must be at least 3 characters".into())
        } else {
            Ok(())
        }
    }
    fn summary(p: &Post) -> String {
        p.body.chars().take(80).collect::<String>()
    }
}
```

Le générateur écrit `src/post_serializer.rs` : déplacez-le vers
`src/blog/post_serializer.rs` et ajoutez `pub mod post_serializer;` à `src/blog/mod.rs`.

Notez que nous n'avons écrit qu'un seul validateur (`title_min_3`) ; les champs **héritent aussi
automatiquement des contraintes du modèle** — `title` voit sa longueur vérifiée contre le
`max_length = 200` du modèle, et une colonne `choices`/`min`/`max` serait vérifiée
également, renvoyant toutes des `422` conviviales à l'écriture. Ajoutez les attributs de sérialiseur `max_length` / `min_length` /
`min` / `max` pour surcharger la borne d'un champ. (Voir le
[guide des sérialiseurs](serializers.md#validation) pour l'histoire complète de la validation.)

### Étape 5 — Échafauder le ViewSet et brancher le sérialiseur

```bash
cargo run -- make:viewset PostViewSet --model Post
```

Modifiez-le pour déclarer la ressource et **brancher le sérialiseur avec l'attribut
`serializer`** — cette seule ligne active la sortie *et* l'entrée pilotées par le sérialiseur :

```rust
// src/blog/post_view_set.rs
use rustango::ViewSet;

use crate::blog::models::Post;

#[derive(ViewSet)]
#[viewset(
    model         = Post,
    fields        = "id, title, body, status, author_id, published_at",
    serializer    = crate::blog::post_serializer::PostSerializer,
    filter_fields = "author_id, status",
    search_fields = "title, body",
    ordering      = "-published_at",
    page_size     = 20,
    allow_anonymous,
)]
pub struct PostViewSet;
```

Le générateur écrit `src/post_view_set.rs`, démarre en `read_only` et importe
`Post` depuis `crate::blog::models`. Déplacez-le vers
`src/blog/post_view_set.rs` comme montré et ajoutez `pub mod post_view_set;` à
`src/blog/mod.rs`.

> `fields` est obligatoire : c'est la liste blanche d'écriture, donc un body ne
> peut fixer aucune autre colonne (par exemple `author_id`). Un sérialiseur la
> restreint encore ; il ne l'élargit jamais.

### Étape 6 — Monter les routes

`startapp` a déjà fusionné `blog::urls::api()` dans `urls::api()`. Laissez-la
telle quelle : elle ne prend pas de pool. Générez plutôt le compositeur de l'app
qui prend le pool avec `cargo run -- make:api_routes blog`, et complétez
`src/blog/api_routes.rs` :

```rust
// src/blog/api_routes.rs
use axum::Router;
use rustango::sql::Pool;

pub fn api(pool: Pool) -> Router<()> {
    Router::new()
        .merge(crate::blog::post_view_set::PostViewSet::router("/posts", pool))
}
```

Ajoutez `pub mod api_routes;` à `src/blog/mod.rs`. Montez-le ensuite dans
`src/main.rs`, après `.api(urls::api())`, où la `Cli` lui donne le pool du
serveur : `.nest_with("/api", |pool| myblog::blog::api_routes::api(pool))`. Le
ViewSet répond désormais sur `/api/posts`. N'imbriquez le préfixe `/api` qu'une
fois : un chemin de ViewSet qui le répète servirait `/api/api/posts`.

### Étape 7 — Le lancer et exercer chaque endpoint

Les posts pointent vers un auteur (`author_id` est une clé étrangère) : chargez-en
d'abord un. Enregistrez ceci sous `fixtures/authors.json` :

```json
[{"model": "Author", "pk": 1, "fields": {"name": "Ada", "email": "ada@example.com"}}]
```

```bash
cargo run -- loaddata fixtures/authors.json
cargo run            # listening on http://127.0.0.1:8080
```

**Créer** (`POST`). Le sérialiseur valide d'abord, puis n'écrit que les
champs qu'il accepte :

```bash
# happy path — note `content` (the renamed `body`) on the way in
curl -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"Hello Rustango","content":"First post body.","status":"published","author_id":1}'
```
```json
{
  "id": 1,
  "title": "Hello Rustango",
  "content": "First post body.",
  "status": "published",
  "author_id": 1,
  "summary": "First post body.",
  "published_at": "2026-01-02T12:00:00Z"
}
```
La réponse est la forme du **sérialiseur** : `body` est revenu sous `content`, le
`summary` calculé est apparu, et `published_at` (en lecture seule, défini par le serveur) est
présent.

**La validation rejette les entrées invalides** avec une `422` —
des tableaux de messages indexés par champ, sous `details` :

```bash
curl -i -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"hi","content":"x","author_id":1}'
# HTTP/1.1 422 Unprocessable Entity
# {"error":"validation_failed","message":"invalid input","status":422,
#  "details":{"title":["title must be at least 3 characters"]}}
```

**Les champs en lecture seule / calculés qu'un client poste sont ignorés** — il ne peut pas injecter
`published_at` ni `summary` :

```bash
curl -X POST localhost:8080/api/posts \
  -H 'content-type: application/json' \
  -d '{"title":"Sneaky","content":"x","author_id":1,"published_at":"1999-01-01T00:00:00Z","summary":"hax"}'
# → published_at is the server value, not 1999; summary is recomputed from body.
```

**Lister** (`GET`) — paginé, chaque ligne dans la forme du sérialiseur :

```bash
curl localhost:8080/api/posts
```
```json
{ "count": 1, "page": 1, "page_size": 20, "last_page": 1, "results": [ { "id": 1, "title": "Hello Rustango", … } ] }
```

**Récupérer / mettre à jour / mise à jour partielle / supprimer :**

```bash
curl localhost:8080/api/posts/1                       # retrieve  → 200
curl -X PUT   localhost:8080/api/posts/1 -H 'content-type: application/json' \
     -d '{"title":"Edited","content":"new body","status":"published","author_id":1}'   # full update → 200
curl -X PATCH localhost:8080/api/posts/1 -H 'content-type: application/json' \
     -d '{"title":"Just the title"}'                   # partial update → 200 (other fields untouched)
curl -X DELETE localhost:8080/api/posts/1              # destroy → 204
```

La validation du `PATCH` s'exécute sur ce que vous envoyez ; les champs en lecture seule restent à leur valeur
serveur même s'ils sont postés.

### Étape 8 — Filtrer, rechercher, trier, paginer

Tout sur l'endpoint de liste, sans code supplémentaire (vous avez déclaré les champs à l'Étape 5) :

```bash
curl 'localhost:8080/api/posts?status=published&author_id=1'      # filter
curl 'localhost:8080/api/posts?status__in=published,archived'     # lookup
curl 'localhost:8080/api/posts?search=rustango'                   # search title+body
curl 'localhost:8080/api/posts?ordering=title'                    # sort (asc)
curl 'localhost:8080/api/posts?page=2&page_size=10'               # paginate
```

### Étape 9 — Le tester

Le framework fournit un client de test in-process — faites des assertions sur de vraies réponses HTTP
sans démarrer de serveur :

```rust
// tests/post_api.rs
use myblog::blog::models::Author;
use myblog::blog::post_view_set::PostViewSet;
use rustango::sql::Pool;
use rustango::testkit::client::TestClient;
use rustango::Auto;
use serde_json::json;

/// The router, and a fresh author for the posts to point at (`author_id`
/// is a foreign key, so an id with no row fails the insert).
async fn app() -> (TestClient, i64) {
    // `cargo test` does not read `.env`; load it as main.rs does.
    let _ = dotenvy::dotenv();
    // `Pool::connect` picks the backend from the URL scheme, so the
    // same test runs against sqlite, Postgres or MySQL.
    let pool = Pool::connect(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
    let mut author = Author {
        id: Auto::default(),
        name: "Test author".into(),
        email: "author@example.com".into(),
    };
    author.save(&pool).await.unwrap();
    let author_id = *author.id.get().unwrap();
    (TestClient::new(PostViewSet::router("/api/posts", pool)), author_id)
}

#[tokio::test]
async fn rejects_short_title() {
    let (client, author_id) = app().await;
    let res = client.post("/api/posts")
        .json(&json!({"title":"hi","content":"x","author_id":author_id}))
        .send().await;
    assert_eq!(res.status, 422);
    assert!(res.json_value()["details"]["title"].is_array());   // field-keyed error shape
}

#[tokio::test]
async fn create_then_list() {
    let (client, author_id) = app().await;
    let created = client.post("/api/posts")
        .json(&json!({"title":"Hello","content":"b","status":"published","author_id":author_id}))
        .send().await;
    assert_eq!(created.status, 201);
    let list = client.get("/api/posts").send().await;
    assert!(list.json_value()["results"].is_array());
}
```

```bash
cargo test --test post_api
```

Voilà une ressource REST complète et validée. Le reste de cette page est la
référence derrière chaque étape.

---

## Le mariage du sérialiseur : entrée + sortie

Brancher un sérialiseur (via `serializer = …` sur le derive, ou `.serializer::<S>()`
sur le builder) change **les deux** directions. Cela fonctionne sur PostgreSQL, MySQL et
SQLite de la même manière.

### Sortie — les réponses sont rendues à travers le sérialiseur

Les réponses de `list`, `retrieve`, `create` et `update` sont produites par
`S::from_model(&row)`, de sorte que les surcharges du sérialiseur façonnent le JSON :

| Champ du sérialiseur | Effet sur la réponse |
|---|---|
| `#[serializer(source = "body")]` | la colonne `body` est émise sous le nom du champ (p. ex. `content`) |
| `#[serializer(method = "fn")]` | un champ calculé apparaît (depuis `Self::fn(&model)`) |
| `#[serializer(read_only)]` | inclus dans la sortie |
| `#[serializer(write_only)]` | **omis** de la sortie |

### Lignes liées : `select_related` et `prefetch_related`

Un champ `nested` ou `slug` a besoin de sa ligne FK, un champ `many` de ses
lignes enfants. Nommez-les sur le builder et les réponses de list, retrieve et
des écritures les chargent :

```rust
let router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "author"])
    .serializer::<PostOut>()
    .select_related(&["author"])            // FK, jointe dans la même requête
    .prefetch_related(&["tags", "comments"]) // M2M / FK inverse, une requête chacune
    .router("/api/posts", pool);
```

Une page coûte les mêmes requêtes pour 3 lignes que pour 100 : la page, son
`count` et une par relation préchargée. Un champ `many` se remplit depuis la
relation que son nom (ou `source`) désigne ; `prefetch_related_filtered("comments", qs)`
lit les enfants via votre propre `QuerySet` (filtré, trié).

Les lignes liées restent dans les scopes de leur propre modèle : un parent
supprimé en douceur (soft delete) ou une ligne qu'un scope de queryset masque n'est
pas chargé, son champ rend donc sa valeur par défaut (une liste vide pour `many`).
Une table liée avec un hook `"view"` fait paniquer le montage, sauf avec
`skip_object_permissions()`. Les champs non chargés rendent aussi leur valeur par défaut ; un champ `nested(strict)` rend `null`.

### Un sérialiseur par action

Une liste a souvent besoin de moins qu'une page de détail : un menu montre le nom
d'un plat, la recette montre tout. Donnez à chaque action son sérialiseur :

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostRow { pub id: i64, pub title: String }            // le menu

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostFull { pub id: i64, pub title: String, pub body: String } // la recette

ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .serializer::<PostFull>()       // toute action sans le sien
    .list_serializer::<PostRow>()   // la liste seulement
    .tenant_router("/api/posts");
```

```text
GET /api/posts      { "count": 1, …, "results": [ { "id": 1, "title": "Hi" } ] }
GET /api/posts/1    { "id": 1, "title": "Hi", "body": "Long text" }
```

- `list_serializer`, `retrieve_serializer`, `create_serializer` et
  `update_serializer` règlent chacun une action ; `update` couvre PUT et PATCH.
  `serializer` sert aux actions que vous n'avez pas nommées. Une action servie par
  le routeur sans aucun sérialiseur, alors qu'une autre en a un, provoque un panic
  au démarrage.
- **La réponse à une écriture utilise le sérialiseur `retrieve`** : le client voit
  le même objet après un enregistrement qu'après un `GET`.
- `?ordering=` et les curseurs utilisent le sérialiseur de la liste : seul ce que la
  liste montre peut la trier.
- Une liste ne charge que les relations que son propre sérialiseur montre. Avec un
  champ `method`, elle garde toutes les jointures `select_related`, car la méthode
  peut lire chacune d'elles.
- Si un sérialiseur met `requires_perm` sur une colonne, tous ceux qui montrent ou
  écrivent cette colonne en ont besoin aussi. Sinon, panic au démarrage : fermer une
  porte à clé ne sert à rien si l'autre est ouverte.
- `#[derive(ViewSet)]` n'a qu'un sérialiseur ; pour un par action, prenez le builder.

### Rendre pour l'appelant

Les lignes sont rendues via `from_model_in` / `to_value_in` avec un
`SerializerContext` : l'utilisateur connecté et les codenames qu'il détient.

```rust
#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
pub struct PostOut {
    pub id: i64,
    #[serializer(source = "body", requires_perm = "posts.audit")]
    pub raw_body: String,                 // omis sans le codename
    #[serializer(method = "is_mine", context)]
    pub mine: bool,
}

impl PostOut {
    fn is_mine(p: &Post, ctx: &SerializerContext) -> bool {
        ctx.user_id().is_some_and(|u| u.get() == p.author_id)
    }
}
```

Sans le codename, un create, update ou partial update qui envoie un champ
`requires_perm` reçoit un `403`. Les codenames ne sont lus que si un sérialiseur
utilise le contexte.

`requires_perm` et `context` exigent tous deux la feature `tenancy`, comme les codenames ci-dessus : sans elle, l'appelant est `None`, donc un champ `requires_perm` est toujours masqué et une écriture qui l'envoie toujours en `403`, même pour un superuser.

**Lire la requête.** Une méthode `context` peut aussi lire la requête :

```rust
fn title(p: &Post, ctx: &SerializerContext) -> String {
    match ctx.header("accept-language") {
        Some("fr") => p.title_fr.clone(),
        _ => p.title.clone(),
    }
}
```

| Méthode | Donne |
|---|---|
| `ctx.header("accept-language")` | un en-tête ; toujours `None` pour `Authorization`, `Proxy-Authorization` et `Cookie`, qui contiennent des secrets |
| `ctx.query("expand")` | une valeur de `?expand=…`, décodée (pour `QUERY`, lue dans son corps) |
| `ctx.extension::<T>()` | une valeur que votre middleware a mise sur la requête |

La requête est un texte écrit par le client : vérifiez-le avant de vous y fier.
Afficher le contexte avec `{:?}` ne montre que l'id de l'utilisateur et
l'indicateur superuser. Dans votre propre handler ou un test unitaire,
`SerializerContext::with_request(&parts)` ajoute la requête.

### Entrée — les requêtes sont validées et filtrées

Sur `create` et `update`, lorsqu'un sérialiseur est enregistré :

1. **La validation s'exécute.** Le `validate()` du sérialiseur — chaque
   `#[serializer(validate = "fn")]` par champ plus le `validate` transversal au niveau
   du conteneur — s'exécute contre le corps JSON. En cas d'échec, la requête est rejetée
   `422 Unprocessable Entity` (`validation_failed`) avec la forme d'erreur indexée par champ
   dans `details` : un objet JSON indexé par nom de champ avec des tableaux de messages, p. ex. `{"title":["title must be at least 3 characters"]}`.
2. **Filtrage des champs modifiables.** Seuls les champs modifiables du sérialiseur sont
   persistés ; les champs `read_only` et `method`/calculés qu'un client poste sont
   **ignorés** (non écrits), et les renommages `source` sont résolus vers la colonne du
   modèle. Ainsi un client ne peut pas définir un champ contrôlé par le serveur en l'incluant dans
   le corps.

> **Les corps sont JSON uniquement par défaut.** Tout autre `Content-Type`, ou
> aucun, donne un `415 unsupported_media_type`, pour qu'un formulaire HTML d'un
> autre site ne puisse pas écrire. `accept_forms()` lit aussi
> `application/x-www-form-urlencoded` ; avec une authentification par cookie ou
> HTTP Basic, montez aussi une couche CSRF. Les corps de formulaire sautent
> `validate()` — il n'y a pas de valeur typée à valider — mais bénéficient tout
> de même du filtrage des champs modifiables.

Sous le capot, ce sont les méthodes `validate()`,
`writable_source_fields()` et `from_writable_json()` du trait `ModelSerializer`, toutes générées par
`#[derive(Serializer)]`. Voir le [guide des sérialiseurs](serializers.md) pour savoir comment
écrire les validateurs.

---

## Les deux façons de définir un ViewSet

Les deux produisent un `axum::Router` des mêmes routes CRUD.

**1. La macro derive** — déclarative, mono-locataire ; branchez un sérialiseur avec
`serializer = …` :

```rust
#[derive(ViewSet)]
#[viewset(
    model         = Post,
    fields        = "id, title, body, status, author_id, published_at",
    serializer    = crate::blog::post_serializer::PostSerializer,
    filter_fields = "author_id, status",
    search_fields = "title, body",
    ordering      = "-published_at",
    page_size     = 20,
    allow_anonymous,
)]
pub struct PostViewSet;

let router = PostViewSet::router("/api/posts", pool);
```

**2. Le builder** — `ViewSet::for_model(...)`, programmatique, tri-dialecte
(PostgreSQL / SQLite / MySQL) et conscient de la multi-location ; branchez un sérialiseur avec
`.serializer::<S>()` :

```rust
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;

let router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .serializer::<PostSerializer>()
    .filter_fields(&["author_id", "status"])
    .search_fields(&["title", "body"])
    .ordering(&[("published_at", true)])    // true = DESC
    .page_size(20)
    .router("/api/posts", pool);       // tri-dialect Pool
```

Optez pour le builder lorsque vous avez besoin de SQLite/MySQL, de la multi-location, d'une
config construite au runtime, ou des extras (throttling, backends de filtre personnalisés, pagination par curseur).

---

## Les endpoints CRUD

Le montage sur `/api/posts` branche les six opérations REST :

| Verbe | Chemin | Action | Succès | Corps |
|---|---|---|---|---|
| `GET` | `/api/posts` | **list** | 200 | enveloppe paginée (voir [Pagination](#pagination)) |
| `POST` | `/api/posts` | **create** | 201 | l'objet créé — *ou un tableau, pour la création en masse* |
| `GET` | `/api/posts/{pk}` | **retrieve** | 200 | l'objet |
| `PUT` | `/api/posts/{pk}` | **update** (complète) | 200 | l'objet mis à jour |
| `PATCH` | `/api/posts/{pk}` | **partial update** | 200 | l'objet mis à jour (seuls les champs fournis changent) |
| `DELETE` | `/api/posts/{pk}` | **destroy** | 204 | vide |

Une barre oblique finale sur le préfixe de montage est optionnelle. Ces six verbes sont branchés,
plus une action de collection `QUERY` (RFC 10008) dès que la fonctionnalité
`admin` est activée. Les routes sont construites avec `axum::routing::get`, donc
axum répond au `HEAD` depuis le handler `GET` ; `OPTIONS` n'est pas branché. La **création en masse** est gratuite : faites un `POST` d'un
*tableau* JSON et chaque élément est inséré dans l'ordre, **au sein d'une transaction**.
Un seul élément invalide rejette tout le lot et **ne laisse rien derrière** — qu'il soit
rattrapé par la validation ou par la base de données.

> Cette seconde moitié était fausse autrefois.
> La validation était atomique ; les écritures étaient un `INSERT` chacune sans
> transaction, si bien qu'une violation d'unicité ou de clé étrangère sur l'élément 5
> validait les éléments 0–4, renvoyait `400 bulk entry 5` et ne nommait aucune des
> lignes créées. Ces violations sont précisément la classe que la validation ne peut
> pas trancher en amont.

Un lot contient au plus 1000 lignes (`max_bulk_create(n)` ; au-delà, c'est une
`413`), et chaque ligne consomme une unité de throttle `create`.

Sur un modèle `#[rustango(soft_delete)]`, `DELETE` horodate la colonne au lieu
de supprimer, et chaque action traite une ligne supprimée en douceur comme
disparue.

---

## Choisir quelles opérations exposer

Pour une ressource en **lecture seule** (list + retrieve uniquement), ajoutez `read_only` :

```rust
#[viewset(model = Post, fields = "id, title", read_only)]    // macro
ViewSet::for_model(Post::SCHEMA, &["id", "title"]).read_only() // builder
```

Pour écarter une seule action d'écriture, appelez `.without(..)` sur le builder.
Le verbe écarté n'est pas monté (il répond `405`) et manque dans le document
OpenAPI. `Update` couvre PUT et PATCH.

```rust
use rustango::api::viewset::WriteAction;

// tout sauf DELETE
ViewSet::for_model(Post::SCHEMA, &["id", "title"]).without(WriteAction::Destroy)
```

---

## Référence de l'attribut `#[viewset(...)]`

| Clé | Exemple | Défaut | Ce qu'elle fait |
|---|---|---|---|
| `model` | `model = Post` | **requis** | Le modèle sur lequel la ressource est construite. |
| `serializer` | `serializer = path::To::S` | aucun | Brancher un sérialiseur pour une **sortie + entrée** typées (voir [ci-dessus](#le-mariage-du-sérialiseur--entrée--sortie)). |
| `fields` | `"id, title, body"` | **obligatoire** | Les seuls champs que les réponses affichent et que les bodies peuvent écrire ; les autres clés sont ignorées. Un sérialiseur la restreint. |
| `filter_fields` | `"author_id, status"` | aucun | Champs filtrables via `?field=value` (+ lookups). |
| `search_fields` | `"title, body"` | aucun | Champs que la boîte `?search=` fait correspondre (OU insensible à la casse). |
| `ordering` | `"-published_at, id"` | aucun | Tri par défaut (`-` = DESC). |
| `page_size` | `20` | 20 | Lignes par page (le `?page_size=` du client est plafonné à 100). |
| `read_only` | *(drapeau)* | désactivé | N'exposer que GET (list + retrieve). |
| `allow_anonymous` | *(drapeau)* | désactivé | Indique que les actions d'écriture sans codename sont voulues ouvertes ; sans lui (ni `read_only`), le montage est refusé. |
| `accept_forms` | *(drapeau)* | désactivé | Lit aussi les corps urlencoded ; sans lui, seul JSON est lu et le reste donne un `415`. |
| `permissions(...)` | `permissions(create = "posts.add")` | aucun | Codenames de permission par action ; exige `tenancy`. |

---

## Référence du builder

`ViewSet::for_model(SCHEMA, &["id", "title"])` prend la liste des champs : les seuls
que les réponses affichent et que les bodies peuvent écrire. Chaque autre méthode renvoie `Self` :

| Méthode | But |
|---|---|
| `serializer::<S>()` | Brancher un sérialiseur pour une sortie + entrée typées (tri-dialecte). |
| `list_serializer::<S>()` / `retrieve_serializer` / `create_serializer` / `update_serializer` | Un autre sérialiseur pour cette action ([exemple](#un-sérialiseur-par-action)). |
| `select_related(&["author"])` | Joindre les lignes FK pour les champs `nested` / `slug`. |
| `prefetch_related(&["tags"])` / `prefetch_related_filtered("tags", qs)` | Charger les champs `many`, une requête par relation. |
| `filter_fields(&["…"])` | Activer le filtrage `?field=value`. |
| `search_fields(&["…"])` | Activer `?search=`. |
| `ordering(&[("field", desc)])` | Ordre de tri par défaut. |
| `ordering_fields(&["…"])` | Liste blanche des champs que `?ordering=` peut utiliser. |
| `page_size(n)` | Taille de page par défaut (≤ 100). |
| `max_page_size(n)` | Relève ou abaisse le plafond client lui-même (100 par défaut). |
| `envelope(Envelope::new("data").field("status", "success"))` | Met chaque corps de succès dans un objet extérieur ([exemple](#garder-la-forme-json-que-vos-clients-connaissent)). |
| `page_size_param("per_page")` | Renomme la clé de requête `?page_size=`. |
| `unpaged(max_rows)` | Envoie toutes les lignes d'un coup, au plus `max_rows` ; au-delà, un `400` ([exemple](#une-liste-courte-sans-pages)). |
| `max_offset(n)` | Ligne la plus profonde pour `?offset=` / `?page=` ; au-delà un 400 (10 000 par défaut, `0` le lève). |
| `count(false)` | Saute le `COUNT(*)` ; `count` vaut alors `null`. |
| `max_bulk_create(n)` | Nombre maximal de lignes qu'une création groupée peut porter (1000 par défaut). |
| `pk_param(name)` | Renomme le paramètre de chemin des routes de détail (`pk_param_name()` le relit). |
| `openapi_query(bool)` | Décrit la route `QUERY` dans le document OpenAPI généré (demande un outillage OpenAPI 3.2). Désactivé par défaut ; la route est montée dans tous les cas. |
| `related_filter(fk_field, backend)` | Limite les lignes cibles qu'une FK du corps peut nommer ; toute autre donne un `422`. |
| `write_hooks(MyHooks)` / `hook_timeout(limit)` | Exécute votre code autour de chaque écriture, dans sa transaction ([exemple](#exécuter-votre-code-quand-une-ligne-est-enregistrée--write_hooks)). |
| `lookup_field("slug")` | Nomme les lignes dans l'URL par ce champ unique ([exemple](#lookup_field--une-belle-url-au-lieu-dun-numéro)). |
| `upsert_on_put()` | Un `PUT` sur une clé absente crée la ligne ([exemple](#upsert_on_put--put-crée-une-ligne-absente)). |
| `singleton()` | Une ligne par appelant au préfixe, choisie par les filter backends ([exemple](#singleton--une-ligne-par-utilisateur-à-une-url-fixe)). |
| `read_only()` | GET uniquement. |
| `allow_anonymous()` | Les écritures sans codename sont voulues ; sans lui, le montage est refusé. |
| `accept_forms()` | Lit aussi les corps urlencoded (par défaut : JSON seul, sinon `415`). |
| `strict_bodies(true)` | Un corps d'écriture (JSON ou formulaire) avec une clé de premier niveau inconnue ou en lecture seule donne un `400` qui nomme chaque clé (par défaut : ignorées). Les clés dans un champ JSON ne sont pas vérifiées. |
| `permissions(ViewSetPerms::default().with_list(…))` / `permissions_for_model::<T>()` | Barrières de codename par action ; les deux exigent `tenancy`. |
| `cursor_pagination("id")` / `cursor_pagination_desc("id")` | Pagination par keyset (saute `COUNT(*)`). Toute colonne NOT NULL totalement ordonnée : entier, horodatage, date, uuid ou chaîne. |
| `limit_offset_pagination()` | Fenêtrage `?limit=&offset=`. |
| `pagination(PaginationStyle::…)` | Définir le style explicitement. |
| `filter_backend(closure)` | Ajouter des prédicats `WHERE` personnalisés au-delà de `filter_fields`. |
| `throttle(…)` / `throttle_all(max, secs)` | Limites de débit à fenêtre fixe par action ; `QUERY` consomme le budget de la liste. |
| `skip_object_permissions()` | Ignore les hooks de permission objet et les scopes de queryset de l'application, pour une API qui protège ses lignes elle-même. Les hooks du framework s'exécutent toujours. |
| `view_hook_scan_cap(n)` | Nombre maximal de lignes qu'une liste lit pour le hook `"view"` (2 000 par défaut, 10 000 dans l'admin ; au plus 100 000) ; au-delà, une liste paginée ou à offset donne un `400` (le mode curseur fonctionne toujours). Un champ de serializer `nested` / `many` / `slug` vers une table avec un hook `view` fait paniquer le montage, sauf avec `skip_object_permissions()` ; les scopes de queryset s'appliquent aux lignes liées. |
| `router(prefix, pool)` | Monter en tri-dialecte (PG / SQLite / MySQL). |
| `tenant_router(prefix)` | *(multi-location)* monter avec résolution du locataire par requête. |

Avec `strict_bodies(true)`, un `POST {"title": "Hi", "titel": "x", "id": 9}`
(`id` est en lecture seule) répond :

```text
400 {"error":"bad_request","message":"invalid input","status":400,
     "details":{"titel":["unknown or read-only field"],"id":["unknown or read-only field"]}}
```

Chaque clé fautive reçoit le même message, donc un refus ne dit pas quelles
colonnes existent. Une clé verrouillée par un codename répond toujours `403`.
Cela fonctionne de la même façon sur chaque backend et dans les deux modes de tenant.

---

## Filtrage, recherche et tri

Tout est piloté par les paramètres de requête sur l'endpoint de **liste**.

**Filtrage** — chaque entrée de `filter_fields` accepte `?field=value` (exact) plus
les lookups via un `__suffix` :

```
?status=published
?author_id__in=1,2,3
?published_at__gte=2026-01-01
?title__icontains=rust
?body__isnull=false
```

Lookups pris en charge : `iexact`, `ne`, `gt`, `gte`, `lt`, `lte`, `in`, `not_in`,
`range` (`lo,hi`), `contains`, `icontains`, `startswith`, `istartswith`,
`endswith`, `iendswith`, `isnull`, et les parties de date `year`, `month`, `day`,
`hour`, `minute`, `second`, `quarter`, `week`, `week_day`, `date`, suivies en
option d'une comparaison (`created_at__date__gte=2026-01-01`). Pas de suffixe =
exact. Une date simple sur un `__gte` / `__lte` de datetime couvre toute cette
journée UTC.

Une valeur vide n'est pas un filtre. Un lookup inconnu ou une valeur qui ne se
parse pas est une `400` qui nomme le paramètre ; avec un `filter_backend`
enregistré, un lookup inconnu est laissé au backend. Les lookups LIKE demandent
un champ chaîne. Les champs absents de `filter_fields` sont ignorés.

**Chemins de clés JSON** — `filter_fields(&["data"])` n'ouvre aucune clé dans `data`.
Listez chaque chemin avec le type JSON dans lequel sa valeur est analysée :

```rust
.filter_json_paths(&[("data__status", JsonAs::String), ("data__count", JsonAs::Number)])
```

`?data__status=open`, `?data__count__gt=5` et `?data__count__in=1,2` filtrent
alors comme les [lookups par chemin de clés](orm.md#lookups-par-chemin-de-clés) de
l'ORM. Seul le chemin listé plus un lookup correspond ; une clé plus profonde
n'est pas un filtre. Une valeur qui ne s'analyse pas dans le type déclaré donne une `400`.

**Recherche** — `?search=term` fait correspondre `search_fields` avec un OU insensible à la casse.

**Tri** — `?ordering=field,-other` (`-` = DESC). Tout champ que la réponse montre
(avec un sérialiseur, les champs qu'il rend) est triable sauf si vous définissez `.ordering_fields([...])` pour le restreindre. Sans paramètre, le
tri par défaut `ordering` s'applique, sinon le `default_order` du modèle ; la
clé primaire départage toujours les égalités. Ils se composent tous.

---

## Pagination

> **Piège — paginez sur un ordre déterministe.** La pagination par numéro de page et par
> limit/offset suppose un tri stable ; trier sur une colonne non unique
> (ou aucune) laisse les lignes se décaler entre les pages — dupliquées ou sautées. Ajoutez toujours
> un départageur unique, p. ex. `ordering = "-published_at, id"`. (Les deux exécutent aussi
> un `COUNT(*)` par appel ; la pagination par curseur le saute pour les grandes tables.)

Trois styles ; le numéro de page est le défaut. L'enveloppe de liste diffère selon le style :

**Numéro de page** (défaut) — `?page=2&page_size=20` :

```json
{ "count": 137, "page": 2, "page_size": 20, "last_page": 7, "results": [ … ] }
```

**Curseur** — `.cursor_pagination("id")` (ou `_desc`) ; saute `COUNT(*)`, idéal
pour les très grandes tables. Le champ doit être **totalement ordonné** : un
entier, un horodatage, une date, un uuid ou une chaîne. `"id"` est le choix
habituel ; un horodatage `created_at` est l'autre, et c'est ce qu'il vous faut
sur une table en ajout seul. Une colonne float, bool, json ou blob panique à la
construction plutôt que d'échouer à chaque requête.
`?cursor=<token>&page_size=20` :

```json
{ "page_size": 20, "next": "<opaque-cursor-or-null>", "results": [ … ] }
```

**Limit/offset** — `.limit_offset_pagination()`. `?limit=20&offset=40` :

```json
{ "count": 137, "limit": 20, "offset": 40, "results": [ … ] }
```

`page_size` / `limit` sont bornés à `max_page_size` (100 par défaut).

### Garder la forme JSON que vos clients connaissent

Les clients d'une ancienne API attendent peut-être chaque réponse dans le même
objet extérieur, une **enveloppe** : la lettre, ce sont vos données ; l'enveloppe,
ce qui les transporte. Ils donnent peut-être aussi un autre nom à la taille de
page. Les deux tiennent en une ligne :

```rust
use rustango::api::viewset::{Envelope, ViewSet};

ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    .envelope(Envelope::new("data").field("status", "success"))
    .page_size_param("per_page")
    .read_only()
    .router("/api/posts", pool.clone())
```

```text
GET /api/posts/1
{ "data": { "id": 1, "title": "Hi" }, "status": "success" }

GET /api/posts?page=2&per_page=10
{ "data": { "count": 137, "page": 2, "page_size": 10, "last_page": 14, "results": [ … ] }, "status": "success" }
```

- L'enveloppe entoure chaque succès : liste, détail, création (une ou plusieurs),
  mise à jour et `QUERY`. Une erreur n'y est jamais (les erreurs se changent avec
  [`ErrorFormat`](api-conventions.md)), et une suppression répond toujours un `204`
  vide.
- `field(name, value)` ajoute une valeur fixe, pour que le document
  [OpenAPI](openapi.md) puisse décrire le même objet.
- `page_size_param` ne renomme que la clé de requête. L'ancien `?page_size=` ne
  fait alors plus rien, et la clé `page_size` de la réponse garde son nom.
  `max_page_size` reste le plafond. `"limit"` convient aussi.
- Un nom qui a déjà un autre sens (`page`, `cursor`, `offset`, `ordering`,
  `search` ou l'un de vos filtres) provoque un panic au démarrage.

Vous construisez vous-même les liens suivant et précédent ? Donnez-leur le même nom :

```rust
use rustango::api::pagination::page_number_links;

let links = page_number_links("/api/posts", 2, 10, 137).page_size_param("per_page");
// links.next == Some("/api/posts?page=3&per_page=10")
```

### Une liste courte sans pages

Certaines tables sont courtes et le restent : pays, devises, réglages. Le client les
veut d'un coup. `unpaged(max_rows)` envoie toutes les lignes :

```rust
ViewSet::for_model(Country::SCHEMA, &["id", "name"])
    .read_only()
    .unpaged(300)
    .router("/api/countries", pool.clone())
```

```text
GET /api/countries
{ "count": 249, "results": [ … ] }
```

- `max_rows` est une limite de sécurité, de 1 à 10 000. Si plus de lignes
  correspondent, la réponse est un `400` qui le dit. Vous ne recevez jamais une liste
  incomplète sans avertissement.
- Les filtres, `?search=` et `?ordering=` marchent ; `?page=` et `?page_size=` ne font rien.
- `count` est le nombre de lignes envoyées : pas de requête `COUNT(*)` en plus.
- Avec la pagination par curseur ou limit/offset, panic au démarrage : choisissez.

### Paginer à la main

Un endpoint écrit à la main ou une liste HTML peuvent utiliser les mêmes aides que le ViewSet. `Paginator` ne connaît que des nombres, jamais des lignes : vous lui donnez le nombre de lignes et la taille de page, puis vous lancez la requête vous-même avec le `limit` et l'`offset` qu'il calcule. Un numéro de page trop petit ou trop grand est ramené dans les bornes, donc un mauvais `?page=` ne produit jamais d'erreur.

```rust
use rustango::api::pagination::{LinkHeaderBuilder, PageInfo, Paginator};

let paginator = Paginator::new(137, 20);             // 137 rows, 20 per page: 7 pages
let page = paginator.get_page(2);
let (limit, offset) = (page.limit(), page.offset()); // 20 and 20

// A `Link` header with first, prev, next and last, ready for an API response.
let link = LinkHeaderBuilder::new("/api/posts")
    .with_page_info(PageInfo::new(2, 7))
    .build();
```

Pour un pager HTML, `paginator.get_elided_page_range(page.number, 3, 2)` donne les marques de `1 2 … 11 12 13 … 49 50`. Pour une très grande table, `CursorPaginator` pagine par une clé plutôt que par un offset ; le `WHERE`, c'est à vous de l'écrire.

---

## Validation

Avec un **sérialiseur branché**, le chemin create/update exécute les
validateurs du sérialiseur et renvoie des `422` indexées par champ — la manière recommandée de valider (voir
[le mariage](#le-mariage-du-sérialiseur--entrée--sortie) et le
[guide des sérialiseurs](serializers.md#validation)). Trois couches s'exécutent :

- **Contraintes déclaratives** — `max_length` / `min_length` / `min` / `max`, et
  par défaut le champ **hérite des** `max_length` / `min` / `max` /
  `choices` **du modèle**. Ainsi une colonne `#[rustango(max_length = 200)]` voit sa longueur vérifiée sur
  l'API sans configuration supplémentaire, transformant des
  `500` de contrainte-BDD potentielles en `422` conviviales avec `details` comme
  `{"title":["Ensure this value has at most 200 characters."]}`.
- **Par champ** `validate = "fn"` et un hook `validate` **transversal** — vos
  règles personnalisées (formats, inter-champs, logique métier).

Indépendamment d'un sérialiseur, le chemin d'écriture applique toujours le **schéma** :

- **Les types sont coercés et vérifiés** — une valeur `i64` / `DateTime` / `Uuid` / `bool`
  invalide est une `400` nommant le champ.
- **Les types JSON doivent convenir au champ** — un nombre, un booléen, un tableau ou
  un objet JSON n'est jamais lu comme du texte : `true` ou `5` sur un champ chaîne, ou `1`
  sur un booléen, est une `400`. Les tableaux et objets ne conviennent qu'aux champs
  JSON, tableau, plage, hstore, vecteur et géométrie. Les chaînes JSON se lisent comme
  avant (`"5"` remplit un champ entier).
- **Requis / NOT NULL** — un champ non-nullable manquant (ou une chaîne vide pour une
  `String` non-nullable) est une `400` ; les champs nullables acceptent le vide → `NULL`.
  Dans un corps JSON seul `null` vaut `NULL` : `""` sur une `String` nullable reste `""`.
- **Nombres** — NaN et l'infini donnent une `400` ; un décimal envoyé comme nombre
  JSON garde tous ses chiffres.
- **Contraintes de base de données** — une clé dupliquée est une `409` (`conflict`) ;
  les clés étrangères et les contraintes check apparaissent comme une `400` sur
  INSERT/UPDATE.

Ainsi, même sans sérialiseur, vous obtenez une validation de type + requis + contrainte-BDD ;
branchez un sérialiseur pour obtenir les vérifications déclaratives de longueur/plage/choix (héritées automatiquement)
plus vos propres règles par champ et inter-champs.

### Formes de réponse en erreur

Chaque erreur de ViewSet est un corps [`ApiError`](api-conventions.md), la même
forme que celle de vos propres handlers :

```json
{"error": "<machine code>", "message": "<sentence>", "status": 400}
```

- `error` est un code stable (`bad_request`, `unauthorized`, `not_found`,
  `validation_failed`, `rate_limited`, `internal_error`, …). Branchez dessus.
- La validation du sérialiseur donne un `422` `validation_failed`, avec la map
  par champ dans `details` :
  `{"title": ["Ensure this value has at most 200 characters."], "non_field_errors": [ … ]}`.
  Les `400` de coercition de type et de champ requis ci-dessus sont
  `bad_request`, avec la raison dans `message` ; un `400` de contrainte de base
  de données retient le texte du driver.
- Un `5xx` ne porte jamais la cause, sauf si `RUSTANGO_DISCLOSE_ERRORS` est
  défini. Elle est journalisée ; `message` reste générique.

**Une autre forme pour les erreurs.** D'anciens clients attendent parfois leur
propre corps d'erreur. Donnez au routeur un format d'erreur, une petite fonction qui
écrit le corps :

```rust
use axum::response::{IntoResponse, Response};
use rustango::http::api_errors::ApiError;
use rustango::http::error_format::{ErrorContext, ErrorFormat, ErrorFormatRouterExt, ErrorRenderer};

struct OldShape;

impl ErrorRenderer for OldShape {
    fn render(&self, err: &ApiError, _: &ErrorContext<'_>) -> Response {
        axum::Json(serde_json::json!({
            "ok": false, "reason": err.message(), "fields": err.details(),
        }))
        .into_response()
    }
}

let app = posts.router("/api/posts", pool.clone()).error_format(ErrorFormat::custom(OldShape));
```

```text
POST /api/posts {"title": "ab"}
422 { "ok": false, "reason": "invalid input", "fields": { "title": ["…"] } }
```

Il écrit chaque refus : corps invalide, permission manquante, `404`. Le statut et les
en-têtes comme `Retry-After` restent. Voir les [formats d'erreur](api-conventions.md).

---

## Permissions et throttling

> **Les lectures sont publiques par défaut, pas les écritures.** Un ViewSet sans
> codename sert list et retrieve à tous, et refuse le montage tant que create,
> update ou destroy n'en ont pas, sauf avec `read_only` ou `allow_anonymous`.

**Les permissions** protègent chaque action par des codenames (OU au sein d'une action) :

```rust
use rustango::api::viewset::{ViewSet, ViewSetPerms};

ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .permissions(ViewSetPerms::default()
        .with_list(vec!["posts.view".into()])
        .with_retrieve(vec!["posts.view".into()])
        .with_create(vec!["posts.add".into()])
        .with_update(vec!["posts.change".into()])
        .with_destroy(vec!["posts.delete".into()]))
    .tenant_router("/api/posts");
```

Chaque action accepte aussi une liste « l'un des », `with_list_any(…)` … `with_destroy_any(…)` :
l'utilisateur doit alors détenir en plus l'un de ces codenames, par exemple `posts.view`
ou `posts.change`. Une requête lit les codenames de l'utilisateur une seule fois, quel
que soit le nombre de vérifications.

Les mêmes règles protègent une route simple : `.require_perm("posts.view")`,
`.require_any_perm(&["posts.view", "posts.change"])` ou
`.require_all_perm(&[…])`, à l'intérieur de `require_auth`. Un handler ou une
action personnalisée lit les codenames de l'appelant avec l'extracteur
`CallerPerms`, qui réutilise la lecture de la requête :

```rust
use rustango::auth::permissions::CallerPerms;

async fn export(perms: CallerPerms) -> StatusCode {
    if !perms.has_any(&["posts.view", "posts.export"]) {
        return StatusCode::FORBIDDEN;
    }
    StatusCode::OK
}
```

`require_perm` accepte les mêmes règles que les décorateurs : un codename, un
`String`, un tableau (tous) ou une `PermRule`. `CallerPerms` lit l'utilisateur
de la couche d'auth, sinon celui de la session du tenant, et marche donc aussi
derrière les gardes des décorateurs.

Sur `tenant_router`, l'utilisateur doit appartenir au tenant routé. Sur un
`.router(prefix, pool)` à pool fixe, seul compte un utilisateur posé par votre
propre couche d'auth mono-base ; l'utilisateur d'un tenant (`require_auth`, une
session) reçoit `403`. Sous tenancy, montez les ViewSets protégés avec `tenant_router`.

Une liste d'action vide = pas de vérification. L'application lit un utilisateur authentifié depuis
la requête (l'intégration d'auth `tenancy`) ; les superusers contournent, un utilisateur manquant
est refusé. `.permissions_for_model::<Post>()` remplit automatiquement les codenames standard
`<table>.view` / `.add` / `.change` / `.delete` (`posts.view`, … pour la table
`posts`). Les codenames exigent la feature `tenancy` : sans elle, un ViewSet qui
en fixe refuse le montage, avec un panic qui indique la solution. Dans une app
mono-base, placez votre propre couche d'auth devant et utilisez `allow_anonymous`,
ou `read_only`. [Prise en main, étape 14](getting-started.md#étape-14--inscription-connexion-et-authentification-jwt) montre
une telle couche en entier : lecture publique, écritures avec un jeton Bearer.

**Permissions objet.** Un ViewSet exécute les mêmes hooks que l'admin
(`register_object_permission!`, `register_queryset_scope!`) : `add` à la
création (un bulk create est tout ou rien, `403` avec `{"details": {"index": i}}`) ;
`view` à la lecture, la mise à jour et la suppression (masqué donne `404`), puis
`change` ou `delete` (`403`, soft delete compris) ; `view` sur les listes (les
lignes masquées sortent de la page et du `count` ; au-delà de
`view_hook_scan_cap`, une liste paginée ou à offset donne un `400` : ajoutez un
scope de queryset ou passez en pagination par curseur). Les scopes de
queryset restreignent chaque lecture et écriture ; une écriture dont la ligne en
sortirait donne un `403`, comme une création ou une mise à jour que le hook `view` masquerait. Les hooks lisent la ligne verrouillée dans la
transaction d'écriture ; un identifiant d'un autre tenant donne un `403`. `change` ne vérifie que la
ligne stockée. `auth::object_permissions::Actor::of(&parts)` indique à un hook qui
demande : un utilisateur de tenant (`TenantUser` : une session d'admin de tenant ou
un jeton d'utilisateur), une session de l'admin nu (`AdminUser`, son id une ligne
de `rustango_admin_users`), un opérateur, un agent ou personne. Un hook qui fait un
`match` sur `Actor` a besoin d'un bras `AdminUser`. Un jeton d'agent n'est jamais superuser. `ViewSet::for_model` et les
cinq vues de template refusent `rustango_api_keys`, `rustango_agents`, `rustango_agent_grants`,
`rustango_operators`, `rustango_admin_users`, les tables de droits
(`rustango_permissions`, `rustango_roles`, `rustango_role_permissions`, `rustango_user_roles`, `rustango_user_permissions`)
et les tables SSO.

**Le throttling** applique des limites à fenêtre fixe par client, par action :

```rust
ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    .throttle_all(60, 60)              // 60 requests / 60s per client, every action
    .router("/api/posts", pool);
```

Au-dessus de la limite → `429 Too Many Requests` + `Retry-After`. Les compteurs sont par processus ;
la clé du client est l'IP client de confiance (`TrustedRealIp`, sinon le socket ; voir [security.md](security.md)).

---

## Exécuter votre code quand une ligne est enregistrée : `write_hooks`

Un **hook** est une de vos fonctions que le framework appelle à un moment précis. Pensez à
un colis : vous pouvez regarder dedans avant de fermer la boîte, et coller une étiquette
après. Écrivez les moments utiles ; les autres ne font rien.

```rust
use rustango::api::viewset::{HookError, ViewSet, WriteCtx, WriteHooks};
use rustango::core::Column as _;
use rustango::http::api_errors::ApiError;

struct PostHooks { mailer: Mailer }

impl WriteHooks for PostHooks {
    type Model = Post;

    async fn before_save(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        if ctx.old().is_some_and(|post| post.locked) {
            return Err(ApiError::conflict("this post is locked").into());
        }
        if let Some(title) = ctx.get(Post::title)? {
            ctx.set(Post::slug, slugify(&title))?;
        }
        Ok(())
    }

    async fn after_save(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
        Event { id: Auto::Unset, name: "saved".into() }.insert_tx(ctx.tx()).await?;
        let mailer = self.mailer.clone();
        ctx.after_commit(async move { mailer.send_news().await });
        Ok(())
    }
}

ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    .write_hooks(PostHooks { mailer })
    .tenant_router("/api/posts");
```

```text
PATCH /api/posts/1 {"title": "New"}
409 { "error": "conflict", "message": "this post is locked", "status": 409 }
```

| Méthode | Quand |
|---|---|
| `before_save` | le corps a passé tous les contrôles, rien n'est encore écrit |
| `after_save` | la ligne est écrite, pas encore validée (commit) |
| `before_delete` / `after_delete` | autour d'une suppression, douce ou non |

Tout se passe dans une seule **transaction** : tout est enregistré, ou rien. Si un hook
renvoie une erreur, la ligne redevient ce qu'elle était.

| Sur `ctx` | Donne |
|---|---|
| `old()` | la ligne stockée avant cette écriture, verrouillée ; `None` à la création |
| `get(Post::title)?` | la valeur que cette écriture stocke ; `None` si elle ne touche pas la colonne |
| `set(Post::slug, "hi")?` | stocke une autre valeur, même dans une colonne que l'API cache ; seulement dans `before_save` |
| `tx()` | la transaction, pour vos propres requêtes |
| `key()` | la clé primaire ; `None` à la création tant que la ligne n'est pas écrite |
| `parts()`, `user_id()`, `is_superuser()` | la requête et l'utilisateur connecté |
| `after_commit(work)` | un travail pour quand la ligne est vraiment enregistrée, comme un e-mail |

Bon à savoir :

- **Ce que vous mettez est contrôlé à nouveau** : les règles du champ, et si l'appelant
  peut lier cette clé étrangère. Avant le commit, la ligne doit rester à la portée de
  l'appelant, sinon la réponse est un `403`.
- `set` refuse une colonne fixée par un filter backend, un identifiant secret, une colonne
  réservée au superuser, celle de la suppression douce, une colonne générée et la clé
  d'une ligne stockée. C'est une erreur du hook, donc un `500` journalisé.
- Une `ApiError` est envoyée telle quelle. Une requête SQL qui échoue donne un `500`. Si la
  base arrête deux écritures qui s'attendent (un **deadlock**), toute l'écriture est
  rejouée une fois, hooks compris ; un autre conflit perdu donne un `503`.
- Un hook tourne aussi quand un `PATCH` ne change rien. Une création groupée exécute tous
  les `before_save`, écrit les lignes, puis exécute tous les `after_save`.
- Le travail `after_commit` est abandonné si l'écriture échoue. La réponse l'attend, et son
  erreur est seulement journalisée. Dans un bloc `atomic` ouvert, il attend ce bloc.
- **Utilisez `ctx.tx()`, pas un pool**, et aucun appel réseau lent dans un hook : d'autres
  requêtes attendent la ligne que vous tenez. Tous les hooks d'une écriture ont 10 secondes
  ensemble, puis la réponse est un `503`. Changez-le avec
  `.hook_timeout(Duration::from_secs(3))`.
- Les signaux de modèle (`post_save` et les autres) ne partent pas pour les écritures d'un
  ViewSet ; utilisez un hook.
- Avec les hooks d'un autre modèle, le routeur panique au démarrage.
- `#[derive(ViewSet)]` n'a pas de hooks ; prenez le builder.

---

## Trouver une ligne par un autre champ, créer par PUT, une ligne par utilisateur

### `lookup_field` : une belle URL au lieu d'un numéro

Par défaut, l'URL nomme une ligne par sa clé primaire : `/api/pages/42`. Un **champ de
recherche** (lookup field) est une autre colonne qui nomme la ligne, par exemple un slug
(un nom court, pratique dans une URL) :

```rust
ViewSet::for_model(Page::SCHEMA, &["id", "slug", "title"])
    .lookup_field("slug")
    .tenant_router("/api/pages");
```

```text
GET /api/pages/hello-world      200 {"id": 42, "slug": "hello-world", "title": "Hello"}
GET /api/pages/Hello-World      404
POST /api/pages {"slug": "news", "title": "News"}
201  Location: /api/pages/news
```

- Le champ doit être unique, non nul, un entier, un texte ou un UUID, et faire partie
  des champs que les réponses montrent. Sinon le routeur panique au démarrage et dit pourquoi.
- La comparaison est exacte sur toutes les bases : `Hello` ne trouve pas `hello`. (MySQL
  ignore souvent la casse ; ici, non.) Sur MySQL, deux slugs qui ne diffèrent que par la
  casse entrent quand même en conflit à l'enregistrement : un `409`.
- Après la recherche, la requête continue avec la clé primaire : toutes les autres
  règles marchent comme avant.

### `upsert_on_put` : PUT crée une ligne absente

Un **upsert**, c'est « mettre à jour, ou insérer si absent ». Avec `upsert_on_put()`,
un `PUT` sur une clé sans ligne la crée, à cette clé :

```rust
ViewSet::for_model(Page::SCHEMA, &["id", "slug", "title"])
    .lookup_field("slug")
    .upsert_on_put()
    .tenant_router("/api/pages");
```

```text
PUT /api/pages/about {"title": "About us"}     201  Location: /api/pages/about
PUT /api/pages/about {"title": "About"}        200  (la ligne existe : remplacée)
```

- Pour créer, l'appelant a besoin du codename de **création** ; pour remplacer, de
  celui de **mise à jour**. Avec un seul des deux, l'autre cas répond `404` ou `403`.
- La création suit les règles de la création : ses champs modifiables, les valeurs
  fixées par les filter backends, ses hooks `add` et sa limite de débit.
- Si le corps nomme une autre clé que l'URL, la réponse est un `400`. Un corps JSON peut
  omettre la clé : elle vient de l'URL.
- La clé doit être choisie par le client : un champ de recherche, ou une clé primaire
  que la base ne numérote pas. Avec une clé auto-numérotée, le routeur panique au démarrage.
- Deux `PUT` pour la même nouvelle clé en même temps : l'un crée la ligne, l'autre la
  remplace. Dans votre propre bloc `atomic` ouvert, le second peut recevoir `409` ou `503`.
- Un appelant qui peut créer peut apprendre qu'une clé est prise, même par une ligne
  qu'il ne voit pas : il reçoit un `404` au lieu d'une nouvelle ligne. Tout champ unique
  en dit autant.

### `singleton` : une ligne par utilisateur, à une URL fixe

Certaines données ont une ligne par utilisateur, comme des réglages. Une route
**singleton** sert cette ligne au préfixe même, sans clé dans l'URL. Votre filter
backend choisit la ligne :

```rust
ViewSet::for_model(Settings::SCHEMA, &["theme", "language"])
    .filter_backend(OwnedBy::new("user_id"))
    .singleton()
    .upsert_on_put()
    .tenant_router("/api/me/settings");
```

```text
GET   /api/me/settings                      404   (rien d'enregistré)
PUT   /api/me/settings {"theme": "dark"}    201
PATCH /api/me/settings {"language": "fr"}  200
GET   /api/me/settings                      200 {"theme": "dark", "language": "fr"}
```

- Seuls `GET`, `PUT` et `PATCH` sont montés : ni liste, ni `POST`, ni `DELETE`.
- Il faut au moins un filter backend, sinon le routeur panique au démarrage.
- Avec `upsert_on_put()`, un `PUT` crée la ligne. Un filter backend doit alors fixer un
  champ **unique** (ici `user_id`), pour que deux premières requêtes ne créent pas deux
  lignes. Sans cela, la création est un `500` journalisé.
- Si le filtre trouve encore deux lignes, la réponse est un `500` journalisé : corrigez le backend.

`#[derive(ViewSet)]` n'a aucun des trois ; utilisez le builder. Ils marchent pareil sur
PostgreSQL, MySQL et SQLite, avec `router` et `tenant_router`.

---

## Actions personnalisées au-delà du CRUD

Il n'existe aucun attribut pour greffer des routes supplémentaires sur un ViewSet — il est strictement les six routes
CRUD. Pour des endpoints supplémentaires, montez vos propres handlers aux côtés du ViewSet :

```rust
use axum::{Router, routing::{get, post}};

let api = Router::new()
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).router("/api/posts", pool.clone()))
    .route("/api/posts/stats", get(post_stats))
    .route("/api/posts/bulk_archive", post(bulk_archive));
```

Pour une logique `WHERE` supplémentaire, `.filter_backend(…)` apporte des prédicats sans une
route séparée.

### Restreindre les lignes au principal authentifié

Un backend s'exécute sur **chaque** action — `list`, `retrieve`, `update`, `destroy` —
il restreint donc le queryset de base sur toutes les routes. Une ligne que le backend exclut est un
**404** sur les routes d'item, pas un 403 : un 403 confirmerait que l'id existe.

L'identité doit provenir de la credential, jamais de la chaîne de requête. Un
filtre `?owner_id=` n'est pas une portée — c'est un paramètre que l'appelant choisit.

Une portée ne restreint que la lecture. Un backend qui possède une colonne implémente
aussi `write_pins` : la création enregistre le propriétaire, la mise à jour ne peut pas le
changer, et `WritePin::Deny` refuse l'écriture avec un 403.

Les portées globales statiques d'un modèle limitent aussi ce qui est lu, pas ce qui est
écrit : une création ou une mise à jour peut sortir de la portée (201 avec la seule clé, ou 204).
Pour une frontière de sécurité, utilisez un backend de filtre avec `write_pins`.

Une écriture ne renvoie sa ligne complète qu'à un appelant qui a la permission
`retrieve` ; les autres reçoivent seulement `{"<pk>": …}` (un par ligne d'un
lot). Une création unitaire envoie aussi un en-tête `Location` qui pointe vers
la route de détail.

Une FK définie par un corps doit nommer une ligne que les portées globales de la
cible montrent ; une mise à jour peut renvoyer la valeur que la ligne contient
déjà. Pour la restreindre davantage, ajoutez un backend pour ce champ ; il
s'exécute sur le modèle cible, et toute autre ligne est une 422 :

```rust
ViewSet::for_model(Comment::SCHEMA, &["id", "body", "post_id"])
    .related_filter("post_id", OwnedBy::column("author_id"))
```

#### `OwnedBy` — le backend fourni

La plupart des ressources possédées ont besoin d'exactement une règle : *les lignes dont la colonne de propriété est
l'appelant*. Nommez la colonne et montez-le.

```rust
use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};
use rustango::api::viewset::{OwnedBy, ViewSet};

let auth = JwtAuth::new(Config::default()); // un seul, qui sert aussi `auth.router()`
ViewSet::for_model(Note::SCHEMA, &["id", "body"])
    .filter_backend(OwnedBy::column("member_id"))
    .tenant_router("/api/notes")
    .layer(axum::middleware::from_fn_with_state(auth.clone(), require_bearer))
```

N'importe quelle colonne fonctionne — `owner_id`, `member_id`, `author_id` — parce que le backend
prend le nom plutôt que de supposer une convention. Il échoue de manière fermée sur les deux
façons dont il peut être erroné : une requête non authentifiée et une colonne que le modèle ne
possède pas correspondent toutes deux à **rien**, de sorte qu'une faute de frappe au moment du montage ne peut pas se transformer en
« aucun prédicat, renvoyer la table ».

`OwnedBy` épingle sa colonne à l'écriture : la création enregistre l'appelant quoi que dise
le corps, la mise à jour ne déplace jamais la ligne, et une écriture sans principal est un 403.

Les superusers ne sont pas spéciaux par défaut ; `.superuser_sees_all()` active l'option, parce que
« les admins voient tout » est une décision produit, pas une décision du framework.

#### Restreindre à un sujet agissant

Certaines apps connectent un compte qui agit pour une autre ligne : un employé sur le
dossier d'un client, un utilisateur de portail lié à une personne.
`OwnedBy::subject(kind, column)` restreint à ce sujet plutôt qu'à l'utilisateur, sur
les mêmes actions et avec la même épingle d'écriture.

```rust
use rustango::auth::{ActingSubject, Principal, SubjectResolver};
use rustango::tenancy::middleware::RouterAuthExt as _;

struct PortalCustomer;

impl SubjectResolver for PortalCustomer {
    async fn resolve(&self, p: &Principal, parts: &mut Parts) -> Option<ActingSubject> {
        let id = customer_of(p.user_id(), parts).await?; // votre recherche vérifiée
        Some(ActingSubject::new("customer", id))
    }
}

ViewSet::for_model(Invoice::SCHEMA, &["id", "customer_id", "total"])
    .filter_backend(OwnedBy::subject("customer", "customer_id"))
    .tenant_router("/api/invoices")
    .resolve_subject(PortalCustomer) // à l'intérieur de la couche d'auth
    .layer(axum::middleware::from_fn_with_state(auth.clone(), require_bearer))
```

Le sujet vient uniquement de votre `SubjectResolver`, monté avec
`resolve_subject` à l'intérieur de la couche d'auth. Il s'exécute une fois par
requête authentifiée ; un en-tête, un champ du corps ou un `ActingSubject` inséré
par un autre code n'est jamais lu. Sans sujet, ou avec un sujet d'un autre type,
l'accès échoue fermé comme sans principal : une liste vide, un 404 sur les éléments
et un 403 à l'écriture. Pour un hook `register_queryset_scope!`,
`ActingSubject::scope(parts, "customer", "customer_id")` donne le même filtre.

#### D'où vient l'identité

[`Principal`] est le seul type d'identité, résolu depuis ce qui a vérifié la
requête — un `Principal` explicite, un `AuthenticatedUser` laissé par une session ou
un middleware Bearer, ou un token d'agent MCP (qui agit en tant que l'utilisateur qui l'a émis).
Il n'authentifie rien lui-même ; il ne lit que ce qu'un middleware de vérification
a déjà prouvé, de sorte que rien ne peut en insérer un sans vérifier d'abord une credential.

`require_bearer` est ce middleware pour une API JSON : il vérifie le token d'accès
contre le locataire résolu, relit la ligne utilisateur (un compte désactivé cesse
de fonctionner à la prochaine requête, pas à l'expiration du token), et insère à la fois
`AuthenticatedUser` et `Principal`. Utilisez-le comme extracteur n'importe où :

```rust
use rustango::auth::{OptionalPrincipal, Principal};

async fn mine(principal: Principal) -> String {          // 401 when absent
    format!("user {}", principal.user_id())
}

async fn home(OptionalPrincipal(who): OptionalPrincipal) -> String {
    who.map_or("anonymous".into(), |p| format!("user {}", p.user_id()))
}
```

#### Écrire votre propre backend

Quand la propriété n'est pas une colonne unique — une équipe partagée, une ligne en suppression douce, une
fenêtre de dates — implémentez le trait et surchargez `filter_with`, qui reçoit
les `Parts` de la requête :

```rust
use std::collections::HashMap;

use axum::http::request::Parts;
use rustango::core::{Filter, ModelSchema, Op, SqlValue, WhereExpr};
use rustango::auth::Principal;
use rustango::api::viewset::{match_nothing, ViewSetFilter};

struct OwnerFilter;

impl ViewSetFilter for OwnerFilter {
    // No principal in hand — fail closed. `vec![]` here would be *no filter*,
    // not a filter matching nothing, and would widen the query to every row.
    fn filter(&self, _p: &HashMap<String, String>, schema: &'static ModelSchema) -> Vec<WhereExpr> {
        vec![match_nothing(schema)]
    }

    fn filter_with(
        &self,
        parts: &Parts,
        _p: &HashMap<String, String>,
        schema: &'static ModelSchema,
    ) -> Vec<WhereExpr> {
        let Some(principal) = Principal::from_parts(parts) else {
            return vec![match_nothing(schema)];
        };
        vec![WhereExpr::Predicate(Filter::new(
            schema.field("owner_id").expect("owner_id").column,
            Op::Eq,
            SqlValue::from(principal.user_id()),
        ))]
    }
}

ViewSet::for_model(Note::SCHEMA, &["id", "body"])
    .filter_backend(OwnerFilter)
    .tenant_router("/api/notes")
```

`filter_with` a `filter` par défaut, de sorte qu'un backend qui n'a pas besoin de la requête
— y compris la forme de closure simple — n'implémente que `filter` comme avant.

`match_nothing` est la branche fail-closed, et mieux vaut l'utiliser que la
réécrire : elle renvoie `col IS NULL AND col IS NOT NULL`, une contradiction qui
ne lie aucun paramètre et s'écrit pareil sur tous les backends. Si elle est
exportée, c'est justement parce que le substitut évident est un `Vec` vide — et
dans une API de filtres, `vec![]` signifie *aucun filtre*, l'inverse de ce à quoi
sert la branche.

---

## Montage

Composez le routeur du ViewSet dans votre app. Mono-locataire, pool statique :

```rust
let api = urls::api()
    .merge(PostViewSet::router("/api/posts", pool.clone()))                          // macro
    .merge(ViewSet::for_model(Author::SCHEMA, &["id", "name"]).router("/api/authors", pool.clone())); // builder
```

Multi-locataire (aucun pool capturé — chaque requête résout sa connexion de locataire) :

```rust
let api = urls::api()
    .merge(ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"]).tenant_router("/api/posts"));
```

`make:api_routes <app>` génère un `api()` par app qui rassemble ces
lignes `.merge(...)`. Il prend le pool : montez-le depuis `main.rs` avec
`.nest_with("/api", |pool| myapp::<app>::api_routes::api(pool))` ; celui de
`--tenant` n'en prend pas et se fusionne dans `urls.rs`.

---

## Prise en charge des backends

- **Le builder + `router` / `tenant_router`** est **tri-dialecte** — PostgreSQL,
  SQLite et MySQL — et c'est le chemin recommandé.
- **Le `router(prefix, pool)` de la macro derive** prend `impl Into<rustango::sql::Pool>` — un `PgPool`, `MySqlPool`, `SqlitePool` ou l'énumération `Pool`. Il n'est pas réservé à Postgres.
- **L'entrée + sortie du sérialiseur** fonctionne sur **les trois backends** (le
  rendu par ligne est tri-dialecte).
- Le filtrage, la recherche, le tri, les trois modes de pagination, les permissions,
  le throttling et la création en masse fonctionnent tous à travers les backends pris en charge sur le
  chemin builder.

---

## Essayez-le

Le flux de bout en bout ci-dessus reflète l'exemple compilable `getting_started_blog`
(Étapes 12–13 du [guide de prise en main](getting-started.md)). Les
propres tests live du framework sous `crates/rustango/tests/viewset_*.rs` sont la
référence exécutable la plus complète — y compris les tests d'entrée/sortie du sérialiseur.
Ils s'exécutent sur SQLite en mémoire mais nécessitent les feature flags correspondants, p. ex. :

```bash
cd crates/rustango
cargo test --features sqlite,tenancy --test viewset_serializer_render_sqlite_live
cargo test --features sqlite,tenancy --test viewset_serializer_input_sqlite_live
cargo test --features sqlite,tenancy --test viewset_sqlite_live
```

---

## Voir aussi

- [Sérialiseurs](serializers.md) — façonner le JSON qu'un ViewSet envoie et valide.
- [Vues HTML](html-views.md) — la contrepartie rendue côté serveur de cette API JSON.
- [OpenAPI](openapi.md) — générer une spec + Swagger UI depuis vos ViewSets.
- [URLs & routage](urls.md) — composer les routeurs de ViewSet dans votre app.
