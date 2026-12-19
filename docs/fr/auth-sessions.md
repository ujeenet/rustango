# Sessions

Une session maintient un utilisateur connecté à travers les requêtes en
remettant au navigateur un **identifiant opaque** dans un cookie et en conservant
tout le reste côté serveur. Le `SessionStore` de **Rustango** place cet état dans
un cache (Redis en production, en mémoire pour les tests), de sorte que le cookie
ne transporte aucun secret et qu'une session peut être **révoquée
instantanément** — supprimez l'entrée et chaque réplique voit la déconnexion à la
requête suivante.

[![Les sessions dans Rustango : le cookie ne contient qu'un identifiant opaque, le SessionStore conserve les données dans Redis, et destroy() les révoque partout](../img/auth-sessions.png)](../img/auth-sessions.png)

> **Source :** `rustango::auth::session_store` (`Session`, `SessionStore`) +
> `rustango::cache` (`BoxedCache`, `InMemoryCache`) — derrière la fonctionnalité
> `sessions` (dans `batteries`, pas dans l'ensemble par défaut ; tire `cache`). Pour un magasin adossé à Redis
> en production, ajoutez la fonctionnalité `cache-redis` (désactivée par défaut)
> pour obtenir `RedisCache`.
>
> **Version exécutable :** les extraits ci-dessous sont copiés depuis l'exemple
> testé [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_sessions.rs)
> — `cargo test -p auth_demo --test auth_sessions`.

> **Un terme vous est inconnu ici ?** *session*, *identifiant opaque*, *cookie*,
> *cache* — voir le [glossaire](glossary.md).

> Compagnon d'approfondissement du [guide de sécurité](security.md). Les
> [Décorateurs d'authentification](auth-decorators.md) ne lisent **pas** ces
> sessions : ils lisent le cookie de connexion tenancy. Pour verrouiller des
> routes sur une session `SessionStore`, écrivez un petit middleware qui charge
> la session et appelle `redirect_to_login` — voir
> [Applications mono-base](auth-decorators.md#applications-mono-base). Pour des
> jetons d'API sans état à la place, voir [JWT](auth-jwt.md).

---

## Table des matières
- [Démarrage rapide](#démarrage-rapide) · [Sessions vs JWT](#sessions-vs-jwt)
- [La couche de session](#la-couche-de-session) · [Lister et révoquer les sessions d'un utilisateur](#lister-et-révoquer-les-sessions-dun-utilisateur)
- [Le sac de session](#le-sac-de-session) · [Le cookie](#le-cookie)
- [Choisir un backend](#choisir-un-backend) · [Expiration et renouvellement glissant](#expiration-et-renouvellement-glissant)
- [Modification en place](#modification-dune-session-en-place) · [Remarques et limites](#remarques-et-limites)

---

## Démarrage rapide

```rust
use rustango::auth::session_store::{Session, SessionStore};
use rustango::cache::{BoxedCache, RedisCache};
use std::sync::Arc;

let store = SessionStore::new(Arc::new(RedisCache::new("redis://localhost/0").await?) as BoxedCache);

// After the password check (see auth-passwords.md): stash who the user is,
// log in → an opaque id bound to the user; set it as the cookie.
let mut session = Session::new();
session.set("user_id", user.id);
let sid = store.login(user.user_id()?, &session).await?;
// Set-Cookie: rustango_session={sid}; HttpOnly; SameSite=Lax; Secure; Path=/

// On later requests: read the id from the cookie, load the session back.
let session = store.load(&sid).await?.unwrap_or_default();
let user_id: Option<i64> = session.get("user_id");

// Logout: drop the server-side entry — the cookie is now meaningless.
store.destroy(&sid).await?;
```

L'identifiant représente 192 bits d'aléa OS-CSPRNG, encodés en base64url sur 32
caractères — bien au-dessus du plancher de 128 bits pour les jetons de session,
et impossible à deviner.

Sous tenancy, limitez le store à chaque requête avec
`store.for_tenant(&TenantSlug::of(&t.org)?)` : l'identifiant ne porte aucun
tenant, et avec un routage par apex et préfixe de chemin un cookie `Path=/`
atteint chaque tenant.

---

## La couche de session

`SessionLayer` s'occupe du cookie à votre place : elle charge la session désignée
par le cookie, la remet aux handlers sous forme de `CurrentSession`, et la
sauvegarde au retour du handler. Le cookie est toujours `HttpOnly`, et `Secure` +
`SameSite=Lax` par défaut ; il vit aussi longtemps que le TTL du magasin.

```rust
use rustango::auth::session_store::{CurrentSession, SessionLayer, SessionStore};

let app = Router::new()
    .route("/login", post(login))
    .route("/me", get(me))
    .layer(SessionLayer::new(SessionStore::new(cache)));

async fn login(session: CurrentSession /* , form … */) -> Result<&'static str, ApiError> {
    // After the password check: a new id, bound to the user.
    session.login(user.user_id()?).await.map_err(ApiError::internal)?;
    session.set("theme", "dark");
    Ok("ok")
}

async fn me(session: CurrentSession) -> String {
    session.user().map(|o| o.to_string()).unwrap_or_default()
}
```

- `login(user)` déplace la session vers un **nouvel identifiant**, si bien qu'un
  identifiant planté avant la connexion ne vaut rien. `cycle_id()` fait de même
  après un changement de droits.
- `logout()` supprime la session et fait expirer le cookie.
- Options : `cookie_name`, `cookie_path`, `cookie_domain`, `same_site`,
  `allow_insecure_for_dev()` (développement en HTTP simple uniquement) et
  `rolling()` (renouvelle le TTL et le cookie à chaque requête).
- Sous tenancy, la couche cantonne le magasin au tenant de la requête. Une
  requête sans contexte de tenant reçoit un 503 ; `allow_global()` la sert
  plutôt depuis l'espace commun à toute la plateforme.
- Une requête n'écrit jamais en retour une session qui s'est terminée pendant
  son exécution (révoquée, ou déconnectée ailleurs) : le cookie est retiré à la
  place.
- Pour un jeton CSRF conservé dans la session, utilisez `SessionLayer::with_csrf`
  — voir [CSRF](security.md#se-protéger-contre-le-csrf).

---

## Lister et révoquer les sessions d'un utilisateur

Les sessions créées par `login` sont liées à l'utilisateur ; vous pouvez donc
afficher « où vous êtes connecté » et y mettre fin :

```rust
let store = session.store(); // the request's store, scoped to its tenant
for s in store.sessions_of(user_id).await? {
    println!("{} since {}", s.key, s.created_at);
}
store.revoke(user_id, &key).await?;                 // one device
store.revoke_all(user_id, session.id().as_deref()).await?; // all but this one
```

Le propriétaire est un `SessionOwner` : un `UserId` ou toute clé choisie par votre application, comme `"op:1"` pour un opérateur (`SessionOwner::from("op:1")`). Il est stocké en texte, donc `UserId::new(1)` et `"op:1"` ne partagent jamais de sessions ; `session.user()?.user_id()` relit un utilisateur.

Le propriétaire est un `UserId` ou toute clé choisie par l'application, par
exemple `"op:1"` pour un opérateur. Il est stocké en texte, donc
`UserId::new(1)` et `"op:1"` ne partagent jamais de sessions ;
`session.user()?.user_id()` relit un utilisateur.

`key` désigne une session dans les listes ; ce n'est pas l'identifiant de
session, si bien qu'une liste ne divulgue jamais un cookie utilisable.
`revoke_all` met aussi fin aux sessions que la liste a manquées (deux connexions
d'un même utilisateur au même instant peuvent faire perdre une entrée), car il
incrémente la génération de révocation de l'utilisateur et les sessions plus
anciennes cessent de se charger. La session conservée reste valide à travers la
sauvegarde propre de la requête, `cycle_id()` compris.

Un utilisateur garde au plus `MAX_SESSIONS_PER_USER` (100) sessions ; une
connexion au-delà met fin à la plus ancienne.

---

## Sessions vs JWT

Les deux répondent à « qui est cette requête ? », avec des compromis opposés :

| | Session | [JWT](auth-jwt.md) |
|---|---|---|
| État | côté serveur (recherche dans le cache par requête) | sans état (jeton auto-contenu) |
| Révocation | **instantanée** — `destroy()` l'entrée | difficile — valide jusqu'à expiration (nécessite une liste de blocage) |
| Idéal pour | applications navigateur, « déconnecter cet utilisateur MAINTENANT » | API, service à service, pas de magasin partagé |

Optez pour les sessions lorsque vous devez déconnecter de force quelqu'un
(changement de mot de passe, « déconnecter tous les appareils », un compte banni).
Optez pour le JWT lorsque vous voulez zéro recherche par requête et que vous
n'avez pas de cache partagé.

---

## Le sac de session

`Session` est un sac typé clé→valeur doté d'un bit d'altération (*dirty bit*), de
sorte que le magasin peut sauter une écriture lorsque rien n'a changé :

```rust
let mut s = Session::new();
s.set("user_id", 42_i64);            // serialize any Serialize value
s.set("role", "editor");
let uid: Option<i64> = s.get("user_id");   // None if absent or wrong type
s.remove("role");
s.clear();                            // wipe everything (e.g. on logout)
```

`get` est **tolérant aux erreurs** : une clé manquante *ou* une valeur qui ne se
désérialise pas dans le type demandé renvoie `None` plutôt que de paniquer — de
sorte qu'un changement de schéma ne provoque jamais d'erreur 500 sur une requête.

---

## Le cookie

Le cookie ne contient que `sid`. Configurez-le avec les attributs de sécurité
dont un cookie de session a besoin :

- **`HttpOnly`** — JavaScript ne peut pas le lire (émousse le vol de jeton par
  XSS).
- **`SameSite=Lax`** — non envoyé sur les sous-requêtes intersites (défense CSRF ;
  associez-le aux [jetons CSRF](security.md#se-protéger-contre-le-csrf) pour les
  envois de formulaire).
- **`Secure`** — HTTPS uniquement (à retirer seulement pour le développement HTTP
  local).
- **`Path=/`** — visible pour toute l'application.

Rien de sensible n'est dans le cookie ; un cookie divulgué est donc exactement
aussi puissant que la session qu'il désigne — et vous pouvez révoquer celle-ci
côté serveur à tout moment.

---

## Choisir un backend

`SessionStore::new` accepte n'importe quel `BoxedCache` :

- **`RedisCache`** — production. Partagé entre les répliques, de sorte qu'une
  connexion sur une instance et une déconnexion sur une autre sont toutes deux
  visibles partout.
- **`InMemoryCache`** — processus unique / tests. Rapide, sans dépendances, mais
  les sessions ne survivent pas à un redémarrage et ne sont pas partagées entre
  les répliques.

```rust
use rustango::cache::{BoxedCache, InMemoryCache};
use std::sync::Arc;

// Tests / single-process:
let store = SessionStore::new(Arc::new(InMemoryCache::new()) as BoxedCache);
```

---

## Expiration et renouvellement glissant

Les sessions ont par défaut une TTL de **2 semaines**. Remplacez-la par magasin,
et appelez `touch` à chaque requête authentifiée pour une expiration glissante
(les utilisateurs actifs restent connectés, les inactifs finissent par expirer) :

```rust
use std::time::Duration;

let store = SessionStore::new(cache).ttl(Duration::from_secs(60 * 60)); // 1 hour

// On each request, after a successful load — extend without rewriting:
store.touch(&sid).await?;   // Ok(false) if the session is already gone
```

---

## Modification d'une session en place

`save` frappe toujours un nouvel identifiant (utilisez-le à la connexion). Pour
modifier une session existante pendant une requête, chargez → mutez →
`save_with_id` sous le même identifiant :

```rust
let mut s = store.load(&sid).await?.unwrap_or_default();
s.set("last_seen", chrono::Utc::now().to_rfc3339());
store.save_with_id(&sid, &s).await?;
```

---

## Remarques et limites

- **La révocation est la fonctionnalité phare** — `destroy()` (déconnexion) et
  l'expiration par TTL prennent toutes deux effet à la requête suivante, sur
  chaque réplique partageant le cache.
- **Les identifiants corrompus ou inconnus se chargent comme `None`**
  (*fail-open*) : un changement de schéma de cache ou un cookie falsifié produit
  une session vide, pas une erreur — la requête est simplement non authentifiée.
- **Le magasin ne pose pas le cookie à votre place** — il gère l'état côté
  serveur ; vous attachez/lisez le cookie `sid` dans votre handler (ou via une
  couche). Cela le rend utilisable depuis n'importe quel câblage de framework.
- **Frappez un nouvel identifiant de session lors d'un changement de privilège**
  (par ex. juste après la connexion) pour éviter la fixation de session — `save`
  le fait déjà puisqu'il génère toujours un nouvel identifiant.


---

## Voir aussi

- [Décorateurs d'authentification](auth-decorators.md)
- [JWT](auth-jwt.md)
- [Backends d'authentification](auth-backends.md)
- [Guide de sécurité](security.md)
