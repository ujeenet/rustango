# Rustango avec actix-web

Le serveur web de Rustango repose sur axum. Mais la partie base de données de
Rustango n'a pas du tout besoin d'axum. Vous pouvez utiliser l'ORM, le pool,
le cache et les migrations depuis une application [actix-web](https://actix.rs).

Cette page construit une petite boutique sur actix-web, pas à pas. À la fin,
vous avez une application qui tourne : une liste de produits, un endpoint pour
créer un produit, un panier gardé dans une session, et des migrations.

> **Un terme est nouveau ?** *pool*, *migration*, *handler*, *session* — voir
> le [glossaire](glossary.md).

## Table des matières

- [Faut-il choisir actix-web ?](#faut-il-choisir-actix-web-)
- [Ce qui marche et ce qui ne marche pas](#ce-qui-marche-et-ce-qui-ne-marche-pas)
- [Étape 1 : Cargo.toml](#étape-1--cargotoml)
- [Étape 2 : le modèle](#étape-2--le-modèle)
- [Étape 3 : d'abord les réglages du pool](#étape-3--dabord-les-réglages-du-pool)
- [Étape 4 : les handlers de liste et de création](#étape-4--les-handlers-de-liste-et-de-création)
- [Étape 5 : une petite session sur le cache en base](#étape-5--une-petite-session-sur-le-cache-en-base)
- [Étape 6 : main et les migrations](#étape-6--main-et-les-migrations)
- [Lancer l'application](#lancer-lapplication)
- [Chiffres mesurés](#chiffres-mesurés)
- [Voir aussi](#voir-aussi)

---

## Faut-il choisir actix-web ?

Réponse courte : prenez axum, sauf si vous avez une raison de ne pas le faire.

**La vitesse n'est pas une raison.** Rustango sur actix-web sert autant de
requêtes par seconde que Rustango sur axum. La plupart des vrais endpoints
attendent la base de données. La base de données se moque du framework web qui
envoie la requête. C'est comme deux camionnettes dans le même bouchon : le
moteur le plus puissant n'aide pas.

actix-web utilise un peu moins de CPU et de mémoire par requête. Sa pile HTTP
est plus petite, et il ne lance aucune des couches de sécurité de Rustango
(en-têtes de sécurité, format d'erreur, garde contre les panics, etc.). Une
partie de cette économie est donc du travail que vous devriez rajouter à la
main.

**Bonnes raisons de choisir actix-web :**

- Vous avez déjà une application actix-web et vous voulez un meilleur ORM dedans.
- Votre équipe connaît bien actix-web.
- Vous voulez seulement l'ORM et les migrations, pas un framework complet.

**Bonnes raisons de rester sur axum :** vous voulez l'admin, des sessions et
une connexion toutes prêtes, le multi-tenant, la ligne de commande `manage` ou
les réglages de sécurité par défaut. Rien de tout cela ne marche sur actix-web.

## Ce qui marche et ce qui ne marche pas

**Marche sur actix-web** (sans aucun axum dans votre build) :

| Partie | Notes |
|---|---|
| L'ORM | `#[derive(Model)]`, `find`, `objects().where_(..).order_by(..).limit(..).fetch(..)`, `save`, les transactions. Voir [L'ORM](orm.md). |
| `rustango::sql::Pool` | Un seul pool, partagé par tous les workers actix. |
| `DatabaseCache` | Un cache clé/valeur dans une table de la base. Feature `cache`. Voir [Cache](caching.md). |
| Les migrations | `rustango::manage::migrate::run` vous donne `dbmigrate make`, `dbmigrate apply`, `dbmigrate status` et les autres commandes. Voir [Moteur de migrations v2](migrations-v2.md). |
| Les trois bases | PostgreSQL, MySQL et SQLite. |

**Seulement axum** (ne marche pas sur actix-web) :

| Partie | Quoi faire à la place |
|---|---|
| `manage::Cli` et `#[rustango::main]` | Utiliser `#[actix_web::main]` et appeler `manage::migrate::run` vous-même ([Étape 6](#étape-6--main-et-les-migrations)). |
| L'admin | Pas de remplacement. |
| `SessionLayer`, `CurrentSession`, les parcours de connexion | Construire une petite session vous-même ([Étape 5](#étape-5--une-petite-session-sur-le-cache-en-base)). |
| `rustango::http::Json`, `ShortcutError` | Utiliser `web::Json` d'actix et votre propre type d'erreur. |
| Les extracteurs de tenancy | Pas de remplacement. |
| Middleware : en-têtes de sécurité, CSRF, format d'erreur, journal d'accès | Utiliser un middleware actix, ou écrire le vôtre. |

## Étape 1 : Cargo.toml

Le point clé est `default-features = false`. Les features par défaut de
Rustango incluent le serveur web. Coupez-les, puis choisissez une base de
données et le cache.

```toml
[package]
name = "shop"
version = "0.1.0"
edition = "2021"

[dependencies]
# Pick one or more: "postgres", "mysql", "sqlite". "cache" gives DatabaseCache.
rustango = { version = "0.98", default-features = false, features = ["postgres", "cache"] }
actix-web = { version = "4", default-features = false, features = ["macros", "cookies"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
chrono = { version = "0.4", default-features = false, features = ["serde", "clock"] }
uuid = { version = "1", features = ["v4"] }
```

Vous voulez vérifier qu'axum a bien disparu ? Lancez `cargo tree | grep axum`.
Rien ne s'affiche.

## Étape 2 : le modèle

Un modèle est une struct Rust liée à une table. Une struct, une table. Tous les
morceaux de code de cette page vont dans un seul fichier, `src/main.rs`, dans
cet ordre.

```rust
use chrono::{DateTime, Utc};
use rustango::prelude::*;
use serde::Serialize;

#[derive(Model, Clone, Debug, Serialize)]
#[rustango(table = "products")]
pub struct Product {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    /// Money as whole cents: 1999 means 19.99. No rounding surprises.
    pub price_cents: i64,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

`Auto<..>` veut dire « c'est la base qui remplit ce champ ». L'id vient de la
base, et `created_at` est rempli à la première sauvegarde.

## Étape 3 : d'abord les réglages du pool

Un **pool** est un ensemble de connexions ouvertes à la base, partagées par
les requêtes. Pensez à une station de taxis : une requête prend un taxi (une
connexion), va jusqu'à la base, puis rend le taxi. Ouvrir une nouvelle
connexion est lent, alors le pool garde quelques taxis qui attendent.

Sur axum, `Cli` prépare le pool pour vous. Sur actix-web, vous le faites
vous-même, avec un seul appel, **avant** le premier `Pool::connect` :

```rust
// The first lines of `main` (the whole `main` is in Step 6).
let mut tuning = rustango::sql::PoolTuning::default();
tuning.max_connections = Some(16); // the size of the taxi rank
rustango::sql::configure_pools(tuning);
```

Pourquoi en premier ? Pour deux raisons.

1. **Chaque pool lit ces réglages à son ouverture.** Un pool ouvert plus tôt
   utilise les valeurs par défaut, et Rustango écrit un avertissement dans le
   journal.
2. **Sur SQLite, cet appel coupe les statistiques mémoire de SQLite.**
   Allumées, chaque allocation mémoire de SQLite prend un verrou partagé par
   tout le processus. Un endpoint de liste très utilisé passe alors le plus
   clair de son temps à faire la queue devant ce verrou. Si un pool SQLite est
   déjà ouvert, l'appel ne peut plus les couper.

Seul le premier appel compte. Les variables d'environnement comme
`RUSTANGO_DB_MAX_CONNECTIONS` gagnent quand même sur les valeurs passées : vous
pouvez donc changer la taille au déploiement. Tous les réglages sont dans
[Réglage de la base de données](database-tuning.md#les-paramètres).

## Étape 4 : les handlers de liste et de création

D'abord, un type d'erreur. actix-web le transforme en réponse HTTP.

```rust
use actix_web::http::StatusCode;
use actix_web::ResponseError;

#[derive(Debug)]
enum ApiError {
    NotFound,
    Db(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("not found"),
            Self::Db(e) => f.write_str(e),
        }
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// Any error with a message becomes a 500.
fn db<E: std::fmt::Display>(e: E) -> ApiError {
    ApiError::Db(e.to_string())
}
```

Une vraie application devrait journaliser l'erreur et envoyer un message
court, pas le texte de la base. Ici, on fait court.

Maintenant, l'état partagé et deux handlers. `AppState` contient le pool et le
cache. actix-web en donne une référence à chaque handler via `web::Data`.

```rust
use actix_web::{get, post, web, HttpResponse};
use rustango::cache::DatabaseCache;
use rustango::sql::Pool;
use serde::Deserialize;

struct AppState {
    pool: Pool,
    cache: DatabaseCache,
}

type ApiResult = Result<HttpResponse, ApiError>;

/// GET /products: the first 50 products, by name.
#[get("/products")]
async fn list_products(st: web::Data<AppState>) -> ApiResult {
    let products = Product::objects()
        .order_by(Product::name.asc())
        .limit(50)
        .fetch(&st.pool)
        .await
        .map_err(db)?;
    Ok(HttpResponse::Ok().json(products))
}

#[derive(Deserialize)]
struct NewProduct {
    name: String,
    price_cents: i64,
}

/// POST /products with {"name": "Teapot", "price_cents": 1999}.
#[post("/products")]
async fn create_product(st: web::Data<AppState>, input: web::Json<NewProduct>) -> ApiResult {
    let input = input.into_inner();
    if input.name.trim().is_empty() || input.price_cents < 0 {
        return Ok(HttpResponse::BadRequest().body("need a name and a price of 0 or more"));
    }
    let mut product = Product {
        id: Auto::default(),
        name: input.name,
        price_cents: input.price_cents,
        created_at: Auto::default(),
    };
    product.save(&st.pool).await.map_err(db)?;
    Ok(HttpResponse::Created().json(product))
}
```

`save` voit que `id` n'est pas encore rempli, donc il insère une nouvelle
ligne. Après l'appel, `product.id` et `product.created_at` contiennent les
valeurs choisies par la base.

## Étape 5 : une petite session sur le cache en base

Une **session** permet au serveur de se souvenir d'un visiteur d'une requête à
l'autre. Le navigateur garde un id aléatoire dans un cookie. Le serveur garde
les données sous cet id. Comme au vestiaire : vous gardez le ticket, eux
gardent le manteau.

Les sessions toutes prêtes de Rustango sont réservées à axum. Mais une petite
session sur `DatabaseCache` se construit vite. Ici, elle garde un panier.

```rust
use std::time::Duration;

use actix_web::cookie::{Cookie, SameSite};
use actix_web::HttpRequest;
use rustango::cache::Cache;

const CART_COOKIE: &str = "cart";
const CART_TTL: Duration = Duration::from_secs(7 * 24 * 3600); // one week

#[derive(Default, Serialize, Deserialize)]
struct Cart {
    product_ids: Vec<i64>,
}

/// The visitor's cart id and cart. A new visitor gets a fresh id and an empty cart.
async fn load_cart(cache: &DatabaseCache, req: &HttpRequest) -> Result<(String, Cart), ApiError> {
    if let Some(cookie) = req.cookie(CART_COOKIE) {
        let id = cookie.value().to_owned();
        if let Some(raw) = cache.get(&format!("cart:{id}")).await.map_err(db)? {
            return Ok((id, serde_json::from_str(&raw).map_err(db)?));
        }
    }
    // 122 random bits from the OS: nobody can guess another visitor's id.
    Ok((uuid::Uuid::new_v4().simple().to_string(), Cart::default()))
}

/// POST /cart/{product_id}: put one product in the cart.
#[post("/cart/{product_id}")]
async fn add_to_cart(
    st: web::Data<AppState>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> ApiResult {
    let product_id = path.into_inner();
    if Product::find(product_id, &st.pool).await.map_err(db)?.is_none() {
        return Err(ApiError::NotFound);
    }
    let (id, mut cart) = load_cart(&st.cache, &req).await?;
    cart.product_ids.push(product_id);
    let raw = serde_json::to_string(&cart).map_err(db)?;
    st.cache
        .set(&format!("cart:{id}"), &raw, Some(CART_TTL))
        .await
        .map_err(db)?;
    let cookie = Cookie::build(CART_COOKIE, id)
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .finish();
    Ok(HttpResponse::Ok().cookie(cookie).json(cart))
}

/// GET /cart: what is in the cart.
#[get("/cart")]
async fn show_cart(st: web::Data<AppState>, req: HttpRequest) -> ApiResult {
    let (_, cart) = load_cart(&st.cache, &req).await?;
    Ok(HttpResponse::Ok().json(cart))
}
```

C'est suffisant pour un panier. Ce n'est **pas** suffisant pour une connexion.
Une session de connexion demande aussi un nouvel id après la connexion, une
protection CSRF, un moyen de se déconnecter partout, et `.secure(true)` sur le
cookie derrière HTTPS. Les [sessions](auth-sessions.md) de Rustango sur axum
font tout cela pour vous.

## Étape 6 : main et les migrations

`main` fait trois choses, dans cet ordre : les réglages du pool, puis le pool,
puis le serveur. Le même binaire lance aussi les migrations quand vous
l'appelez avec `manage`.

```rust
use std::path::Path;

use actix_web::{App, HttpServer};
use rustango::sql::{configure_pools, PoolTuning};

#[actix_web::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Pool settings, before any pool exists (Step 3).
    let mut tuning = PoolTuning::default();
    tuning.max_connections = Some(16);
    configure_pools(tuning);

    // `cargo run -- manage dbmigrate apply` and friends.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("manage") {
        return manage(&args[1..]).await;
    }

    // 2. One pool for the whole app.
    let pool = Pool::connect(&std::env::var("DATABASE_URL")?).await?;
    let cache = DatabaseCache::new(pool.clone(), "shop_cache");
    cache.ensure_table().await?; // creates the cache table if it is missing
    let state = web::Data::new(AppState { pool, cache });

    // 3. The server. This closure runs once per worker thread,
    //    so it only clones the handle. Never open a pool in here.
    HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .service(list_products)
            .service(create_product)
            .service(add_to_cart)
            .service(show_cart)
    })
    .bind(("127.0.0.1", 8080))?
    .run()
    .await?;
    Ok(())
}

/// Rustango's migration commands, without `manage::Cli`.
async fn manage(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let dir = Path::new("migrations");
    // Commands that need no database, such as `--help`.
    if let Some(done) = rustango::manage::migrate::run_pool_free(args, dir, &mut std::io::stdout()) {
        return Ok(done?);
    }
    let pool = Pool::connect(&std::env::var("DATABASE_URL")?).await?;
    rustango::manage::migrate::run(&pool, dir, args.to_vec()).await?;
    Ok(())
}
```

Pourquoi un seul pool pour tous les workers ? actix-web démarre un thread
worker par cœur de CPU et appelle la closure de `HttpServer::new` une fois dans
chacun. Un pool ouvert là-dedans vous donnerait une station de taxis par
worker : 8 workers × 16 connexions = 128 connexions, et votre base n'en
accepte peut-être que 100.

Vous préférez mettre les migrations dans le binaire, sans dossier
`migrations/` sur le serveur ? Utilisez `embed_migrations!` et
`migrate_embedded_v2` : voir [Embarquer](migrations-v2.md#embarquer).

## Lancer l'application

Commencez avec SQLite, la base la plus simple pour essayer. Passez la feature
de `Cargo.toml` à `"sqlite"`, puis :

```bash
export DATABASE_URL="sqlite://shop.db?mode=rwc"

cargo run -- manage dbmigrate make     # writes the first migration from your model
cargo run -- manage dbmigrate apply    # creates the products table
cargo run -- manage dbmigrate status   # shows what is applied

cargo run --release                    # starts the shop on 127.0.0.1:8080
```

Dans un autre terminal :

```bash
curl -X POST localhost:8080/products \
  -H 'content-type: application/json' \
  -d '{"name": "Teapot", "price_cents": 1999}'
# {"id":1,"name":"Teapot","price_cents":1999,"created_at":"..."}

curl localhost:8080/products
# [{"id":1,"name":"Teapot",...}]

curl -c jar.txt -b jar.txt -X POST localhost:8080/cart/1
curl -c jar.txt -b jar.txt localhost:8080/cart
# {"product_ids":[1]}
```

`-c` et `-b` font garder le cookie à curl, comme un navigateur. Sans eux,
chaque requête est un nouveau visiteur avec un panier vide. (Très équitable,
mais pas terrible pour les ventes.)

Pour PostgreSQL ou MySQL, changez la feature et l'URL. Rien d'autre ne change.

<!-- measured-version -->
## Chiffres mesurés

Ces chiffres viennent d'un seul benchmark, mesuré avec la version 0.97.1 le
2026-12-19. Machine : Apple M3 Pro, 4 threads workers, un pool de 16, l'outil
de charge sur la même machine. Ils bougent un peu d'une version à l'autre. Les
tableaux complets sont sur la page [Benchmarks](benchmarks.md).

| | actix-web | axum (`Cli`) |
|---|--:|--:|
| Requêtes par seconde, endpoints base de données (PostgreSQL et MySQL) | pareil | pareil |
| CPU par requête, texte brut, 64 clients | environ 22 % de moins | référence |
| Allocations mémoire par requête, lecture d'une ligne | 41 | 119 |
| Mémoire (RSS), lecture d'une ligne sur PostgreSQL | 16 Mio | 23 Mio |

- La partie ORM coûte pareil des deux côtés. La différence, c'est la pile HTTP
  et les couches que `Cli` ajoute.
- La session faite main ci-dessus était environ 1,5 fois plus rapide que la
  session axum de Rustango. Ce n'est pas actix-web qui est plus rapide. Elle
  lit 2 lignes par requête, la session de Rustango en lit 3, car elle vérifie
  aussi si les sessions de l'utilisateur ont été révoquées. Moins de travail,
  c'est plus rapide, et aussi moins sûr.
- Une application actix-web qui sautait `configure_pools` servait l'endpoint de
  liste SQLite 7 à 10 fois plus lentement. C'est le verrou de
  l'[Étape 3](#étape-3--dabord-les-réglages-du-pool).

## Voir aussi

- [Rendre Rustango rapide sur axum](speed-tuning.md) : mimalloc, taille du pool, workers.
- [Réglage de la base de données](database-tuning.md) : tous les réglages du pool.
- [L'ORM](orm.md) : requêtes, filtres, transactions.
- [Moteur de migrations v2](migrations-v2.md) : toutes les commandes `dbmigrate`.
- [Cache](caching.md) : `DatabaseCache` et les autres backends de cache.
