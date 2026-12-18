# Conventions d'API

> **À qui s'adresse cette page.** Il s'agit d'une **référence avancée destinée aux développeurs Rust** qui travaillent *avec* ou *sur* le code du framework — elle explique les conventions de nommage, de types de retour et de modules derrière l'API Rust de Rustango. Ce **n'est pas** un guide pour *appeler* l'API REST d'une application Rustango via HTTP. Si c'est ce que vous cherchez, commencez par les [ViewSets](viewsets.md) (construire une API REST) et le [glossaire](glossary.md) (termes en langage clair) ; revenez ici une fois que vous écrirez du Rust contre le framework.

Cette page explique les patterns que suit l'API de **Rustango**, afin que vous puissiez prédire le comportement de n'importe quelle méthode avant même d'en lire la documentation. Si vous contribuez ou auditez une fonctionnalité, ce sont les règles à connaître.

[![Convention de nommage de Rustango : le suffixe de la méthode indique ce qu'elle attend — `*_on` pour un pool typé, forme nue pour le pool multi-backend, et signaux sans pool](../img/api-conventions.png)](../img/api-conventions.png)

## Table des matières

- [Naming](#nommage)
- [Constructors](#constructeurs)
- [Return types](#types-de-retour)
- [Async vs sync](#async-vs-sync)
- [The pool argument](#largument-pool)
- [Filtering](#filtrage)
- [Errors](#erreurs)
- [Module naming](#nommage-des-modules)
- [Builders vs config structs](#builders-vs-structs-de-config)
- [Feature flags](#feature-flags)
- [Macros vs runtime](#macros-vs-runtime)
- [Contributing](#contribuer)

---

## Nommage

Le nom d'une méthode indique ce qu'elle fait. Une fois ces suffixes assimilés, vous pouvez deviner la majeure partie de l'API.

### Fonctions

- **`fetch(&pool)`, `count(&pool)`, `first(&pool)`, `find(pk, &pool)`** — le nom nu prend un `rustango::sql::Pool` et constitue le chemin ordinaire. Il fonctionne sur Postgres, MySQL et SQLite, en choisissant le dialecte en interne. C'est ce que veut la quasi-totalité du code applicatif. La règle couvre les méthodes de `Model` et `QuerySet`. Les fonctions libres de `tenancy`, `auth` et modules voisins (`has_perm`, `authenticate_user`) prennent aussi le nom nu.
- **`fetch_on(executor)`, `count_on(executor)`** — le suffixe `_on` signifie « exécute ceci contre l'*executor* que je te fournis » — une connexion ou une transaction ouverte plutôt que le pool. À utiliser quand il faut plusieurs instructions dans une même transaction. `fetch_on` / `first_on` / `count_on` / `exists_on` et le `fetch_on` de `values` / `aggregate` acceptent n'importe quel `SqlExecutor` (`&mut PoolConn`, `&mut PoolTx`, `&Pool`) sur les trois backends ; le reste de la famille `_on` aussi.
- **Les écritures suivent la même règle.** `save(&pool)`, `insert(&pool)`, `delete(&pool)`, `upsert(&pool)` et `bulk_insert(rows, &pool)` prennent un `rustango::sql::Pool` sur chaque backend ; leurs formes `_on` prennent n'importe quel `SqlExecutor`. Un modèle audité refuse les formes `_on` : utilisez alors les variantes `&pool`. Les anciens noms `_pool` de ces méthodes (`save_pool`, `insert_pool`, `delete_pool`) ont été supprimés en 0.80.0.
- **`from_X(value)`** — convertit DEPUIS une autre valeur (par ex. `from_model(post)`, `from_base32(s)`).
- **`with_X(value)`** — une méthode de builder qui définit une option et retourne l'objet, ce qui permet d'enchaîner les appels (par ex. `with_default_ttl(d)`, `with_access_ttl(secs)`).
- **`new()`** — le constructeur minimal. Les arguments qu'il prend sont des dépendances obligatoires (par ex. `RedisCache::new(url)` — vous ne pouvez pas construire le cache sans une URL).

### Types

Ils suivent la casse standard de Rust, la même que la distinction de PEP 8 en Python entre classes et fonctions :

- **`PascalCase`** — types, traits et variantes d'enum (comme les classes Python).
- **`snake_case`** — modules, fonctions, champs et variables locales.
- **`SCREAMING_SNAKE_CASE`** — constantes, plus la constante `Model::SCHEMA` que la macro derive génère pour chaque modèle.
- **`Boxed*`** — un alias pour `Arc<dyn Trait>`, un pointeur partagé thread-safe vers un objet-trait (la façon Rust de conserver « n'importe quelle implémentation de cette interface »). Par exemple `BoxedCache = Arc<dyn Cache>`. C'est le type standard pour un backend interchangeable que vous pouvez remplacer.

### Modules

- **Singulier** lorsque le module contient UN seul type ou concept principal : `cache`, `email`, `storage`, `signed_url`, `request_id`.
- **Pluriel** lorsque le module contient une COLLECTION d'éléments : `api_keys`, `passwords`, `forms`, `signals`.

---

## Constructeurs

La façon de construire un objet dépend de ce dont il a besoin. Il existe quelques formes standard :

| Pattern | Quand | Exemple |
|---|---|---|
| `T::new()` | Minimal — aucune dépendance obligatoire | `InMemoryCache::new()`, `Validator::new()` |
| `T::new(arg)` | Une dépendance obligatoire | `EnvSecrets::with_prefix(s)`, `RedisCache::new(url)` |
| `T::with_X(arg)` | Surcharge de style builder après `new()` | `InMemoryCache::with_default_ttl(d)`, `JwtLifecycle::new(s)
    .with_access_ttl(60)` |
| `T::from_X(arg)` | Convertir DEPUIS Y | `TotpSecret::from_base32(s)`, `Locale::new(s)` (parfois `from_str`) |
| `T::for_Y(arg)` | Construire un T restreint à un Y spécifique | `ViewSet::for_model(schema, &fields)` |

**À éviter :** `T::with_X_and_Y_and_Z(a, b, c)` — un seul constructeur qui prend tout. Découpez-le plutôt en `new(...)` plus des appels chaînés `.with_*()`.

---

## Types de retour

Le type de retour d'une méthode indique comment elle peut échouer. Rust n'a pas d'exceptions, donc l'échec fait partie de la valeur de retour. Il existe trois formes.

**`Result<T, E>`** — comme une fonction qui soit retourne une valeur, soit lève une exception. Vous obtenez soit la valeur `T`, soit une erreur `E` avec des détails. À utiliser pour les opérations qui peuvent échouer et où le *pourquoi* importe :
- E/S : `Post::objects().fetch(&pool).await -> Result<Vec<Post>, ExecError>`
- Validation : `Form::parse(data) -> Result<Self, FormErrors>`
- Émission : `JwtLifecycle::issue_pair_with(uid, claims) -> Result<_, JwtIssueError>`

**`Option<T>`** — soit une valeur (`Some`), soit rien (`None`), comme un champ nullable. À utiliser quand « rien trouvé » est un résultat normal et que vous n'avez pas besoin d'un message d'erreur expliquant pourquoi :
- Recherches : `cache.get(k) -> Result<Option<String>, _>` (le `Result` couvre l'échec d'E/S ; l'`Option` couvre « clé absente »)
- Vérification : `async JwtLifecycle::verify_access(token) -> Option<Claims>` (« expiré ou invalide » est un résultat attendu, donc `None` suffit)
- Lectures de config optionnelles : `env::optional("FOO") -> Result<Option<T>, _>`

**`bool`** — un simple oui/non quand aucun détail supplémentaire n'est nécessaire :
- `cache.exists(k) -> Result<bool, _>` (le `Result` couvre l'E/S ; le `bool` est la réponse)
- `async JwtLifecycle::revoke(token) -> bool` (true = ajouté à la liste noire)
- `disconnect_pre_save(id) -> bool` (true = une entrée a été retirée)

**`Result<Option<T>>` ou `Result<T>` avec une erreur `NotFound` ?** Les deux peuvent exprimer « la recherche a échoué », alors choisissez selon le caractère exceptionnel de « non trouvé » :
- Utilisez `Result<Option<T>>` quand « non trouvé » est courant — votre code se ramifie de toute façon presque toujours sur `Some`/`None`.
- Utilisez `Result<T>` avec une variante d'erreur `NotFound` quand « non trouvé » est exceptionnel — quelque chose que vous consigneriez en avertissement ou transformeriez en 404.

---

## Async vs sync

La règle générale : si une méthode attend quelque chose (la base de données, le réseau ou le disque), elle est `async` et vous devez la `.await`. Si elle ne fait que calculer, c'est un appel sync normal. Ce tableau le détaille.

| Opération | Sync ou async ? |
|---|---|
| Méthode de trait qui touche l'E/S (BDD, réseau, fichier) | **async** |
| Méthode de trait purement calculatoire (`hash`, `verify`, `encode`) | **sync** |
| Méthodes de builder (`with_X`, setters chaînables) | **sync** |
| Macros (`derive(Model)`, `derive(Serializer)`) | **N/A** (à la compilation) |
| Signal `connect_*` (enregistre un récepteur) | **sync** |
| Signal `send_*` (dispatche vers des récepteurs async) | **async** |

**Exception :** `Cache::set` est `async` même si la version en mémoire (`InMemoryCache::set`) n'attend jamais réellement. Le trait est modelé pour le cas Redis, qui, lui, attend. C'est intentionnel : une méthode de trait devrait être `async` si *une seule* implémentation raisonnable a besoin d'attendre, afin que tous les backends partagent une même signature.

---

## L'argument pool

Chaque appel ORM prend un pool ou un executor (le handle de base de données) comme **dernier** argument. Vous passez la connexion à chaque fois, plutôt que de vous appuyer sur un état global caché :

```rust
post.save(&pool).await?
Post::objects().filter(...).fetch_on(&pool).await?
send_post_save(&post, ctx).await                  // ⚠️ no pool — signals are pool-free
```

**Une seule exception :** les signaux ne prennent pas de pool, car ils ne touchent jamais la base de données. La règle tient : tout ce qui atteint la BDD prend le pool ; tout ce qui ne l'atteint pas, non.

**Pourquoi le passer à chaque fois ?** Rust préfère les dépendances visibles à un état global caché. L'alternative évidente — conserver la connexion dans un stockage thread-local — s'effondre dans le monde async de Rust, où une tâche peut sauter d'un thread à l'autre en plein milieu d'une requête. L'inconvénient, c'est plus de saisie ; l'avantage, c'est que vous pouvez faire un grep sur chaque endroit qui touche la base de données.

Si vous vous retrouvez à faire transiter `&pool` à travers dix couches d'appels de fonctions, acceptez un `E: SqlExecutor` une seule fois au point d'entrée public et laissez les helpers internes partager cette unique connexion.

---

## Filtrage

Il y a trois façons de filtrer un queryset, et elles se combinent toutes dans une même requête. Choisissez selon la provenance du filtre.

```rust
// 1. HTTP query string (set via ViewSet filter_fields, parsed at request time)
//    GET /api/posts?author_id=42&status__ne=archived

// 2. String-keyed (lookup at compile of the queryset; runtime field name resolution)
Post::objects().filter("author_id", 42_i64);                // equality
Post::objects().filter_op("author_id", Op::Gt, 42_i64);     // any operator

// 3. Typed columns (compile-time field check)
Post::objects().where_(Post::author_id.eq(42));
```

| Syntaxe | À utiliser quand |
|---|---|
| Requête HTTP | Endpoints d'API publics — le ViewSet les analyse pour vous depuis la chaîne de requête |
| `.filter` / `.filter_op` par clé-chaîne | Code CRUD générique ou d'admin, où les noms de champs viennent de la config et ne sont pas connus à la compilation |
| `.where_` typé | Le code de votre application — le choix par défaut recommandé. Le compilateur vérifie que le champ existe et que les types correspondent |

Vous pouvez **mélanger les trois** dans un même queryset.

---

## Erreurs

**Rustango** compte **plus de 20 types d'erreur** — un par module — au lieu d'une unique classe d'exception fourre-tout. Ils forment une hiérarchie souple, et un type de plus haut niveau les relie de sorte que vous les manipulez rarement individuellement.

| Couche | Module | Type d'erreur |
|---|---|---|
| E/S ORM | `sql::*` | `ExecError` |
| Écrivain SQL de l'ORM | `sql::*` | `SqlError` (variante de `ExecError::Sql`) |
| Migrations | `migrate::*` | `MigrateError` |
| Formulaires | `forms::*` | `FormError` (simple) + `FormErrors` (multiple) + `ModelFormError` |
| Cache | `cache::*` | `CacheError` |
| Email | `email::*` | `MailError` |
| Stockage | `storage::*` | `StorageError` |
| Backends d'authentification | `tenancy::auth_backends` | `AuthError` |
| JWT | `tenancy::jwt_lifecycle` | `JwtIssueError` |
| Clés d'API | `api_keys::*` | `ApiKeyError` |
| Mots de passe | `passwords::*` | `PasswordError` |
| Webhooks | `webhook::*` | `EmptySigningKey` depuis `sign` ; `verify_*` retourne un `bool` |
| URLs signées | `signed_url::*` | `SignedUrlError` |
| Fixtures | `fixtures::*` | `FixtureError` |
| Filtre IP | `ip_filter::*` | `IpFilterError` |
| i18n | `i18n::*` | `I18nError` |
| Env | `env::*` | `EnvError` |
| Secrets | `secrets::*` | `SecretsError` |
| Réponses d'API | `api_errors::*` | `ApiError` (forme HTTP, pas interne) |

Pour bifurquer sur une erreur de base de données, interrogez l'`ExecError` lui-même : `e.is_not_found()` (aucune ligne ne correspond), `e.is_unique_violation()` (un conflit UNIQUE ou de clé primaire) et `e.db_code()` (le SQLSTATE, ou le code étendu de SQLite) fonctionnent sur tous les backends. Ne faites pas de match sur l'erreur du pilote dans `ExecError::Driver`.

**Celle à utiliser dans les handlers :** il existe une enum `RustangoError` de plus haut niveau (exportée depuis `lib.rs`, avec l'alias `RustangoResult<T> = Result<T, RustangoError>`). Elle enveloppe chacune des erreurs ci-dessus via des conversions `From`, si bien que l'opérateur `?` promeut automatiquement toute erreur de module vers elle. Elle implémente aussi `IntoResponse`, ce qui signifie que chaque variante est mappée vers un statut HTTP sensé lorsqu'elle est retournée depuis un handler. La répartition est simple : utilisez les erreurs spécifiques par module au plus profond de votre code, et `RustangoError` / `RustangoResult` à la frontière du handler. Pour les erreurs provenant de crates tierces, `RustangoError::other(msg)` / `RustangoError::other_from(e)` enveloppent n'importe quel `std::error::Error + Send + Sync + 'static`.

**Un exemple de handler :**

```rust
use axum::http::StatusCode;
use rustango::http::api_errors::ApiError;

async fn handler() -> Result<Json<Post>, ApiError> {
    let post = Post::objects().find(1, &pool).await
        // journalise la cause ; le client reçoit un message 500 générique
        .map_err(|e| ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "load post", e))?
        .ok_or_else(|| ApiError::not_found("no such post"))?;
    Ok(Json(post))
}
```

Ne mettez pas `e.to_string()` dans `ApiError::internal` : cela envoie l'erreur de base de données au client. `ApiError::logged` journalise la cause d'un 5xx et envoie un message générique (sauf si `RUSTANGO_DISCLOSE_ERRORS` l'autorise).

`ApiError` implémente `IntoResponse`, si bien que le retourner produit automatiquement sa forme JSON : `{"error": <machine code>, "message": …, "status": …, "details": …}`. Lisez ses parties avec `status()`, `code()`, `message()` et `details()`.

Les erreurs JSON du framework lui-même utilisent la même forme : ViewSets, rejets de tenant et de `Principal`, media, endpoints JSON de l'admin, limites de corps, limites de débit et mode maintenance. Un `5xx` journalise sa cause et envoie un `message` générique. Voir [ViewSets — formes de réponse en erreur](viewsets.md#formes-de-réponse-en-erreur).

### Un seul format d'erreur

Chaque erreur à laquelle le framework répond lui-même utilise un seul format : un chemin inconnu (404), une mauvaise méthode (405, avec `Allow`), un corps refusé (400/413/415/422), le limiteur de débit (429, avec `Retry-After`), le CSRF (403), les gardes d'auth (`login_required_or_401`, `permission_required_or_403` et les règles d'accès des vues générées : 401/403/503), le filtre IP (403), l'auth Basic de l'admin (401, avec `WWW-Authenticate`), les erreurs de ViewSet, la limite de corps (413), le timeout de requête (504), un panic (500), la maintenance (503), et chaque `ApiError` qu'un handler retourne. `Cli`, `AppBuilder` et le `Builder` de tenancy montent le rendu. Choisissez le format une fois :

```toml
[errors]
format = "problem"   # ou en code : Cli::new().error_format(ErrorFormat::ProblemDetails)
```

- `ErrorFormat::Rustango` (par défaut) : le JSON d'`ApiError` ci-dessus.
- `ErrorFormat::ProblemDetails` : RFC 7807 `application/problem+json`, `type` = `about:blank`, `instance` = le chemin de la requête (jamais la query).
- `ErrorFormat::custom(renderer)` : votre `ErrorRenderer`. Il reçoit l'`ApiError` et un `ErrorContext` avec seulement la méthode, la route trouvée, l'id de requête et l'en-tête `Accept`, et retourne le corps. Seuls son corps, `Content-Type` et `Vary` sont utilisés ; le statut et les autres en-têtes restent ceux du framework. Un rendu qui choisit son corps selon `Accept` doit poser `Vary: Accept`, sinon un cache peut servir le format d'un client à un autre.

Une réponse que votre handler construit sans `ApiError`, comme un simple `StatusCode::NOT_FOUND` ou un 400 en texte brut, passe telle quelle, tout comme le `.fallback()` de votre routeur. Le message 5xx d'une app est remplacé par un texte fixe sauf si `RUSTANGO_DISCLOSE_ERRORS` est actif ; les messages fixes du framework, comme `under maintenance`, sont gardés, et `details` est gardé. Avec `[errors] enabled`, navigateurs et htmx reçoivent toujours la page d'erreur HTML.

Les corps de requête invalides reçoivent le format si vous extrayez avec `rustango::http::{Json, Form, Query, Path}` au lieu de ceux d'axum. Ils fonctionnent comme ceux d'axum, répondent à un rejet par un `ApiError` marqué, et refusent un octet NUL par un 400 :

```rust
use rustango::http::{Json, Path};

async fn update(Path(id): Path<i64>, Json(body): Json<NewPost>) -> Result<Json<Post>, ApiError> { /* … */ }
```

Retourné, `Json` envoie les mêmes octets et le même `Content-Type` qu'`axum::Json`, pour moins cher ; une valeur qui ne se sérialise pas donne un `ApiError` 500.

Sur un routeur que vous servez vous-même, montez le rendu après toutes les routes :

```rust
use rustango::http::error_format::{ErrorFormat, ErrorFormatRouterExt};

let app = routes.error_format(ErrorFormat::ProblemDetails);
```

Le même chemin inconnu dans chaque format (`title` est le libellé du statut, ou le code d'erreur s'il en diffère) :

```text
Rustango        404 application/json          {"error":"not_found","message":"not found","status":404}
ProblemDetails  404 application/problem+json  {"type":"about:blank","title":"Not Found","status":404,"detail":"not found","instance":"/nope"}
```

Un rendu personnalisé retourne n'importe quel corps. Celui-ci envoie du texte brut :

```rust
use axum::response::{IntoResponse, Response};
use rustango::http::api_errors::ApiError;
use rustango::http::error_format::{ErrorContext, ErrorFormat, ErrorRenderer};

struct PlainText;

impl ErrorRenderer for PlainText {
    fn render(&self, err: &ApiError, _cx: &ErrorContext<'_>) -> Response {
        format!("{} {}", err.code(), err.message()).into_response()
    }
}

let app = routes.error_format(ErrorFormat::custom(PlainText));
```

**Où le régler.** `Cli::error_format` l'emporte sur `[errors] format` ; un avertissement est journalisé si les deux sont posés. `AppBuilder::error_format` et `server::Builder::error_format` (tenancy) prennent la même valeur. Le défaut est `ErrorFormat::Rustango`.

**Erreurs.** Un `[errors] format` autre que `"rustango"` ou `"problem"` arrête le démarrage avec `UnknownErrorFormat`.

**Features.** `ErrorFormat` et `ApiError` n'ont besoin que d'axum. Les extracteurs `rustango::http::{Json, Form, Query, Path}` ont besoin d'`admin` ou de `template_views` (tous deux dans `default` et `batteries`).

**Tenancy.** Le `Builder` de tenancy monte le rendu tout à l'extérieur de toute l'app, donc les routes et l'admin de chaque tenant répondent dans un seul format. Il vaut par processus, pas par tenant.

Le format ne dépend pas du backend de base de données.

---

## Nommage des modules

Le nom d'un module devrait vous permettre de **deviner les noms des types qu'il contient** sans ouvrir le fichier.

| Module | Héberge | Confiance de recherche |
|---|---|---|
| `cache` | le trait `Cache`, les impls `*Cache` | élevée |
| `email` | le trait `Mailer`, `Email`, les impls `*Mailer` | élevée |
| `storage` | le trait `Storage`, les impls `*Storage` | élevée |
| `signed_url` | les fonctions libres `sign`, `verify` | moyenne |
| `text` | les fonctions libres `slugify`, `html_escape`, `truncate` | moyenne |
| `api_keys` | les fonctions libres `generate_key`, `verify_key`, `split_token` | moyenne |

**À éviter :** un module qui contient un fourre-tout hétéroclite (`utils`, `helpers`, `common`). Si vous ne pouvez pas nommer le concept unique qu'il couvre, il ne devrait pas être un module.

---

## Builders vs structs de config

Il y a deux façons de fournir un objet configuré. Choisissez selon la manière dont les utilisateurs le paramétreront.

### Builder : setters chaînés, pas de `Default`

```rust
let l = SecurityHeadersLayer::strict()
    .csp(...)
    .header("x-extra", "v");
```

À utiliser quand :
- La plupart des utilisateurs partent d'un préréglage et l'ajustent
- Les setters expriment une intention (par ex. `.errors_only()` se lit mieux que `.log_success(false)`)
- Le struct a de nombreux champs optionnels (10+)

### Struct de config : définir les champs directement, se rabattre sur `Default`

```rust
let mut e = Email::new()
    .to("ada@example.com")
    .subject("Welcome")
    .body("Hello");
e.html_body = Some("<p>Hello</p>".into()); // public fields stay assignable
```

À utiliser quand :
- Les utilisateurs veulent être explicites sur chaque champ
- La réflexion / sérialisation importe
- La mise à jour sur place est courante (`config.field = ...`)

**En règle générale, **Rustango** utilise des builders** pour les middlewares HTTP (`security_headers`, `cors`, `rate_limit`, `access_log`, et ainsi de suite) et des structs de config pour les simples porteurs de données (`Email`, l'état interne de `RateLimitLayer`).

---

## Feature flags

Une *feature* est un flag de build Cargo (le `[features]` de `Cargo.toml`) qui active ou désactive un pan du crate — la liste des briques installées de votre application, mais résolue à la compilation. Chaque module qui tire une dépendance supplémentaire se trouve derrière l'une d'elles. L'ensemble par défaut, c'est « vous en voulez presque certainement » :

```toml
default = ["postgres", "manage", "admin", "config", "serializer", "runserver",
           "template_views", "email"]

# every optional battery, without the backend; the old `default`
batteries = [
    "manage", "admin", "config", "forms", "serializer", "cache", "signals",
    "email", "storage", "scheduler", "secrets", "totp", "webhook",
    "webhook-delivery", "api_keys", "passwords", "signed_url", "notifications",
    "casts", "jobs", "jobs-postgres", "auth_flows", "sse", "websocket",
    "oauth2", "http-client", "compression", "openapi", "csp-nonce", "sessions",
    "hmac-auth", "jwt", "uploads", "storage-s3", "storage-azure", "media",
    "runserver", "template_views",
]
```

L'indirection est délibérée : `batteries` est un nom unique qu'un crate en aval
peut désactiver — `default-features = false, features = ["postgres"]` — sans
avoir à recopier la liste. Il permet aussi de tout garder et de choisir un autre
backend : `default-features = false, features = ["batteries", "sqlite"]`. L'alternative, tout écrire dans `default`, obligerait
quiconque s'en retire à connaître toute la liste.

**Désactivées par défaut :** les features qui tirent de lourdes dépendances ou des services externes :
- `tenancy` — ajoute `argon2`, `hmac`, `sha2`, `cookie`, `tower` (la plupart des applications n'en ont pas besoin)
- `cache-redis` — ajoute la crate `redis` (la plupart des applications se contentent du cache en mémoire)
- `csrf` — activée automatiquement par `admin`, mais aussi disponible seule

Pour réduire un binaire qui n'a pas besoin de tout, désactivez les valeurs par défaut et ne listez que ce que vous utilisez :

```toml
rustango = { version = "0.97", default-features = false, features = ["postgres", "admin"] }
```

---

## Macros vs runtime

Une *macro* est du code qui génère du code à la compilation (`#[derive(Model)]` et consorts). Elle s'exécute à chaque build, et le compilateur vérifie le résultat. La répartition ci-dessous décide de ce qui est fait par une macro versus du simple code au runtime.

| Préoccupation | Macro ou runtime ? |
|---|---|
| Métadonnées de schéma pour `inventory` | macro (`#[derive(Model)]`) |
| Construction de requêtes pilotée par le schéma | runtime (utilise le `&'static ModelSchema` issu de la macro) |
| Parsing de formulaire | macro pour le struct (`#[derive(Form)]`) ; runtime pour la logique de parsing |
| Sélection des champs du serializer | macro (`#[derive(Serializer)]`) — émet un `from_model` + une impl `Serialize` personnalisée |
| Opérations de migration | runtime (diff de `SchemaSnapshot`) |
| Dispatch de signal | runtime (registre indexé par `TypeId`, pas de macro par modèle) |
| Filtrage par pattern des backends d'authentification | runtime (`#[async_trait]` sur `AuthBackend`) |

**Règle :** utilisez une macro pour tout ce que le compilateur peut vérifier d'emblée (les noms de champs doivent exister, les types doivent correspondre). Utilisez du code au runtime pour tout ce qui varie par requête ou par déploiement.

---

## Contribuer

Lorsque vous ajoutez une nouvelle fonctionnalité, suivez ces étapes :

1. **Un module par concept**, dans `crates/rustango/src/<name>.rs` ou `<name>/mod.rs`.
2. **Ajoutez de la rustdoc au niveau du module** avec un exemple « Quick start » dans un bloc `// ignore`.
3. **Ajoutez un feature flag si vous tirez une nouvelle dépendance** — nommez-le d'après le module (`feature = "<name>"`).
4. **Ré-exportez le module depuis `lib.rs`** avec une rustdoc d'une ligne.
5. **Placez les tests unitaires dans le même fichier**, derrière `#[cfg(test)] mod tests` — pas de base de données à moins d'en avoir vraiment besoin.
6. **Placez les tests d'intégration dans `crates/rustango/tests/<name>.rs`** pour le scénario de bout en bout.
7. **N'ajoutez pas de nouveau type d'erreur à moins que les existants ne conviennent pas** — étendez d'abord une enum existante.
8. **Suivez le [guide des types de retour](#types-de-retour)** au moment de choisir entre `Result`, `Option` ou `bool`.
9. **Vous ajoutez une sous-commande `manage` ?** Câblez-la dans le dispatcher `match cmd` et `print_help`, ajoutez un test dans `crates/rustango/tests/migrate_manage.rs`, et documentez une ligne dans `docs/manage.md`.
10. **Mettez à jour `CHANGELOG.md`** avec une entrée `Added` sous la prochaine version.

Lorsque vous cassez l'API :
- Marquez l'ancien élément `#[deprecated(since = "...", note = "use X instead")]` et conservez-le pendant une version mineure complète avant de le retirer.
- Consignez-le dans `CHANGELOG.md` sous `Breaking changes`.
- Faites le lien vers le chemin de migration depuis les notes de version.
