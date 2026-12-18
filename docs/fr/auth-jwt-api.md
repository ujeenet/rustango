# API d'authentification JWT

Le module [JWT autonome](auth-jwt.md) signe et vérifie un seul token. Une vraie
API a besoin de tout le **cycle de vie** : un token d'*accès* à courte durée, un
token de *rafraîchissement* à longue durée, la rotation au rafraîchissement, et
la **révocation** pour la déconnexion. **Rustango** fournit tout cela sous la
forme de `JwtLifecycle` — et un routeur clé en main qui monte pour vous
`POST /api/auth/login`, `/refresh`, `/logout`, et `GET /me`.

[![API d'authentification JWT : login émet une paire access+refresh, refresh effectue une rotation et met en liste noire l'ancien token, logout révoque via un magasin de JTI](../img/auth-jwt-api.png)](../img/auth-jwt-api.png)

> **Source :** `rustango::tenancy::jwt_lifecycle` (`JwtLifecycle`, `JwtTokenPair`,
> `JwtClaims`) et `rustango::tenancy::auth_routes` (`JwtAuth`, `Config`) +
> `rustango::auth::jti_store` (`JtiStore`, `CacheJtiStore`, `InMemoryJtiStore`) — derrière `jwt` +
> `tenancy`.
>
> **Version exécutable :** le moteur de tokens est couvert par le test
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_jwt_api.rs) —
> `cargo test -p auth_demo --test auth_jwt_api`. Les endpoints HTTP sont
> cloisonnés par tenant et éprouvés de bout en bout par le propre
> `crates/rustango/tests/tenant_auth_live.rs` du framework.

> **Un terme vous est inconnu ?** *token d'accès/de rafraîchissement*,
> *rotation*, *révocation* — voir le [glossaire](glossary.md).

> Complément approfondi de la section « Émettre et rafraîchir des JWT » du
> [Guide de sécurité](security.md). Pour un token unique géré manuellement, voir
> plutôt [JWT (autonome)](auth-jwt.md).

---

## Table des matières
- [Le routeur intégré](#le-routeur-intégré) · [Le câblage](#le-câblage)
- [Le moteur de tokens](#le-moteur-de-tokens-jwtlifecycle) · [Rafraîchissement et rotation](#rafraîchissement-et-rotation)
- [Révocation et le magasin de JTI](#révocation-et-le-magasin-de-jti) · [Claims personnalisés](#claims-personnalisés)
- [Notes et limites](#notes-et-limites)

---

## Le routeur intégré

`JwtAuth::router()` monte les quatre endpoints standard sur la table `rustango_users`
propre à chaque tenant — les ~50 lignes de boilerplate de login que tout projet
réécrit sinon :

| Méthode | Chemin | Corps / Auth | Renvoie |
|---|---|---|---|
| POST | `/api/auth/login` | `{username, password}` | `{access, refresh, user}` |
| POST | `/api/auth/refresh` | `{refresh}` | `{access, refresh}` |
| POST | `/api/auth/logout` | `Authorization: Bearer <access>` + `{refresh}` optionnel | `204` (révoque les deux JTI) |
| GET | `/api/auth/me` | `Authorization: Bearer <access>` | `{user_id, username, is_superuser}` |

Login vérifie le mot de passe avec [argon2id](auth-passwords.md), puis émet une
paire. Un mauvais mot de passe, un utilisateur inconnu et un compte inactif
reçoivent tous le même `401 invalid credentials`, donc l'endpoint ne révèle pas
les comptes. Les logins partagent les limites de débit et le verrouillage de
compte du login admin du tenant : au-delà de la limite la réponse est `429`, et
`503` quand le hachage des mots de passe est saturé. `/me` répond `403` pour un
compte inactif. Un refresh ou un logout que le store JTI n'a pas pu enregistrer
répond `503` avec `Retry-After`. Les chemins, TTL et la clé de signature sont configurables via
`Config`.

## Le câblage

```rust
use axum::middleware::from_fn_with_state;
use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};

let auth = JwtAuth::new(Config::default());
rustango::manage::Cli::new()
    .tenancy()
    .api(my_app::urls::api()
        .layer(from_fn_with_state(auth.clone(), require_bearer)) // vos routes
        .merge(auth.router()))                                   // /api/auth/*
    .run()
    .await
```

Avec `server::Builder::atomic_requests`, passez `auth.router()` à
`.auth_routes(..)` au lieu de le fusionner dans `.api()` : les routes d'auth
du framework restent hors de la transaction de la requête.

Avec `Cli::with_csrf()`, un appel JSON ou Bearer sans cookie vers le préfixe
par défaut `/api/auth` n'a pas besoin de jeton CSRF ; voir [la protection CSRF](security.md)
pour la règle et pour un autre préfixe.

Construisez **un seul** `JwtAuth` et passez-en des clones partout. Chaque
instance a sa propre liste de révocation en mémoire : avec deux, un logout sur
le routeur n'est pas vu par `require_bearer`, et le token reste valide jusqu'à
son expiration. Un `jti_store` partagé (Redis, base de données) supprime aussi
cette séparation.

`require_bearer` et `/me` n'acceptent que des tokens émis par `/login` ou
`/refresh`, et les refusent dès que l'utilisateur se déconnecte n'importe où ou
change de mot de passe.

`Config::default()` signe avec `RUSTANGO_SESSION_SECRET` (la même clé que le
cookie de session admin, décodée du base64) et utilise des TTL de 15 min pour
l'accès / 7 jours pour le rafraîchissement. `JwtAuth::new` panique quand la clé
fait moins de 32 octets, donc un serveur mal configuré refuse de démarrer. `Config` est `#[non_exhaustive]` : partez de
`Config::default()` et chaînez un setter `with_<field>` par champ, par exemple
`Config::default().with_access_ttl_secs(600)`. Les
champs de `Config` :

| Champ | Défaut | Rôle |
|---|---|---|
| `prefix` | `/api/auth` | préfixe d'URL des quatre endpoints |
| `access_ttl_secs` | `900` | durée de vie du token d'accès |
| `refresh_ttl_secs` | 7 jours | durée de vie du token de rafraîchissement |
| `refresh_absolute_ttl_secs` | 30 jours | durée maximale d'un login à travers les rafraîchissements ; doit être > 0 |
| `refresh_reuse_grace_secs` | `10` | fenêtre de nouvel essai après une rotation ; `0` traite toute réutilisation comme un vol |
| `refresh_per_minute` | `30` | rafraîchissements par utilisateur et par minute dans ce processus ; au-delà un 429 ; `0` le désactive |
| `session_secret` | `None` | clé de signature explicite au lieu de `RUSTANGO_SESSION_SECRET` |
| `jti_store` | `None` | magasin de révocation ; `None` est un `DbJtiStore` sur le registre de la requête |
| `issuer` | `None` | `iss` écrit dans chaque token et exigé à la vérification |
| `audience` | `None` | `aud` écrit dans chaque token et exigé à la vérification |
| `extra_claims` | `None` | hook qui ajoute des claims aux deux tokens au login et à chaque rafraîchissement |

`extra_claims` reçoit un `ClaimsContext` (`user_id`, `username`,
`is_superuser`, `tenant_slug`). Renvoyer un nom réservé (`sub`, `exp`, `iat`,
`jti`, `typ`, `iss`, `aud`, `kind`) fait échouer le login en `500` ; `tenant`, `org_id`,
`pwf`, `sat` et `fam` appartiennent au routeur. Avec la fonctionnalité `config`,
`Config::with_jwt_settings(&settings.auth.jwt)` lit `access_ttl_secs`,
`refresh_ttl_secs`, `issuer` et `audience` depuis `[auth.jwt]`. Cette section
n'a pas d'autres clés. Un `JwtBackend` que vous construisez prend aussi
`with_issuer` / `with_audience`.

Les endpoints s'exécutent dans le contexte du tenant, montez-les donc dans une
application tenancy. Pour un type de base tenant autre que celui par défaut,
utilisez `router_for::<DB>()` et `require_bearer_for::<DB>`.
`auth.lifecycle()` donne le `JwtLifecycle` sous-jacent, et
`auth.verify_for_tenant(bearer, &tenant)` fait les mêmes contrôles que
`require_bearer` et renvoie l'id utilisateur.

```sh
# Login → access + refresh
curl -sX POST localhost:8080/api/auth/login \
  -H 'content-type: application/json' \
  -d '{"username":"alice","password":"hunter2hunter"}'

# Appeler un endpoint protégé
curl localhost:8080/api/auth/me -H "Authorization: Bearer $ACCESS"
```

---

## Le moteur de tokens (`JwtLifecycle`)

Sous le routeur se trouve `JwtLifecycle` — utilisable directement si vous voulez
le cycle de vie sans la forme HTTP intégrée :

```rust
use rustango::auth::jti_store::InMemoryJtiStore;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::tenancy::jwt_lifecycle::JwtLifecycle;
use std::sync::Arc;

// Hors de `JwtAuth`, un lifecycle a besoin d'un magasin, sinon il refuse tous les tokens.
// InMemoryJtiStore vaut pour un seul processus ; voir la section sur le magasin JTI plus bas.
let jwt = JwtLifecycle::new(SessionSecret::try_from(key_bytes)?)
    .with_jti_store(Arc::new(InMemoryJtiStore::new()));

// Login : émettre la paire.
let pair = jwt.issue_pair(user_id);
// → pair.access  (TTL court, à envoyer dans l'en-tête Authorization)
// → pair.refresh (TTL long, à stocker dans un cookie HttpOnly / stockage sécurisé)

// Requête authentifiée : vérifier le token d'accès.
match jwt.verify_access(&access).await {
    Some(claims) => { /* claims.user_id_in(scope)? est le UserId */ }
    None => { /* 401 : invalide, expiré, révoqué, ou mauvais type */ }
}
```

`JwtLifecycle::new` prend un `SessionSecret` ; `SessionSecret::try_from(bytes)`
refuse une clé de moins de 32 octets avant qu'elle n'atteigne le cycle de vie. Les TTL valent par défaut 15 min / 7 jours ; changez-les avec
`.with_access_ttl(secs)` et `.with_refresh_ttl(secs)`.
`issue_access_with(user_id, custom)` émet un token d'accès seul, sans moitié de
rafraîchissement, et `blacklist_size()` indique à peu près combien de JTI sont
révoqués (`0` pour un magasin qui ne sait pas compter).

Les claims portent leur sorte dans `typ`, un `TokenType` (`jwt_lifecycle::TokenType::Access`
ou `Refresh`), pas une chaîne : comparez avec ces variantes. `user_id_in(scope)`
renvoie `Result<UserId, ClaimsError>`, et `agent_id_in(scope)` l'`AgentId` d'un
token d'agent. Un token sans `iat` est refusé partout. Une paire issue de
`refresh` garde le `iat` de la connexion, donc logout-all et un changement de mot
de passe terminent aussi une chaîne rafraîchie. Les claims personnalisés nommés
`iat`, `tenant`, `org_id`, `kind`, `pwf`, `sat` ou `fam` sont refusés ; émettez un
token lié à un tenant avec `issue_pair_for_tenant` / `issue_access_for_tenant`.
Pour émettre une paire juste après un logout-all, utilisez `issue_pair_for_user` /
`issue_pair_for_tenant_user`.

Les tokens d'accès et de rafraîchissement ne sont **pas interchangeables** —
`verify_access` rejette un token de rafraîchissement et vice versa, de sorte
qu'un token d'accès à courte durée volé ne peut pas servir à en forger de
nouveaux :

```rust
let pair = jwt.issue_pair(UserId::new(42));
assert!(jwt.verify_refresh(&pair.access).await.is_none());
assert!(jwt.verify_access(&pair.refresh).await.is_none());
```

---

## Rafraîchissement et rotation

`refresh` échange un token de rafraîchissement valide contre une **nouvelle
paire** et met en liste noire le JTI de l'ancien token de rafraîchissement —
expiration glissante avec des tokens de rafraîchissement à usage unique (le
rejeu de l'ancien est refusé) :

```rust
let pair = jwt.issue_pair(UserId::new(7));
let rotated = jwt.refresh(&pair.refresh).await.expect("refresh ok");
assert_ne!(pair.access, rotated.access);
assert!(jwt.refresh(&pair.refresh).await.is_none());   // l'ancien refresh est maintenant mort
```

Par défaut, `refresh` **préserve** les claims personnalisés du token. Si les
permissions ont pu changer (rôle révoqué, portée réduite), utilisez
`refresh_with(token, new_claims)` pour substituer un payload frais tout en
mettant quand même en liste noire l'ancien JTI de rafraîchissement. Les claims
du framework (liaison au tenant, session) sont conservés.

`POST /api/auth/refresh` ajoute trois contrôles : un changement de mot de passe depuis le
login termine la chaîne, aucune chaîne ne dépasse `Config::refresh_absolute_ttl_secs`
(30 jours) depuis le login, et rejouer un token déjà renouvelé révoque toute la chaîne. Une
nouvelle tentative dans environ `Config::refresh_reuse_grace_secs` (10–20 s) après la
rotation reçoit seulement un 401 : un client honnête qui a envoyé deux rafraîchissements
reste connecté ; le prix est qu'un voleur dans cette fenêtre ne déclenche pas la
révocation. La révocation ne vaut que ce que vaut le magasin de JTI (un magasin en mémoire
oublie au redémarrage).

---

## Révocation et le magasin de JTI

Chaque token porte un `jti` unique. `revoke` l'ajoute à une liste noire de sorte
que les appels `verify_*` suivants échouent jusqu'à ce que le token ait de toute
façon expiré — c'est ce qu'appelle `POST /api/auth/logout`. Il ne vérifie que
la signature, donc il accepte aussi un token expiré, et il renvoie `false` pour
un token qu'il ne peut pas vérifier :

```rust
let pair = jwt.issue_pair(UserId::new(1));
assert!(jwt.revoke(&pair.access).await);
assert!(jwt.verify_access(&pair.access).await.is_none());
```

### Envoyez le token de rafraîchissement à `/logout`

Ne révoquer que le bearer met fin à un token qui aurait de toute façon expiré en
quelques minutes. Le token de rafraîchissement est celui qui vit des jours, et
il peut émettre de nouveaux tokens d'accès pendant toute sa TTL — une
déconnexion qui le laisse en vie ne termine donc pas la session, elle la reporte :

```jsonc
POST /api/auth/logout
Authorization: Bearer <access>
{ "refresh": "<refresh>" }        // révoque aussi la moitié à longue durée
```

Le corps est optionnel, donc les clients écrits pour l'ancien endpoint
continuent de fonctionner sans changement — ils révoquent simplement moins.
Envoyez-le. Les deux moitiés sont rattachées au locataire appelant, de sorte
qu'un sous-domaine ne peut pas révoquer le token d'un autre.

La liste noire réside dans un `JtiStore` interchangeable. Le défaut est un `DbJtiStore` (la table
`rustango_used_jti` dans la base registry), de sorte qu'une déconnexion sur une réplica est honorée par toutes et
survit à un redémarrage. `JwtAuth` et le routeur MCP le lient à la registry du contexte de tenant qu'ils servent ; tant
qu'une requête ne l'a pas fait, le lifecycle refuse chaque token. Un `JwtLifecycle` utilisé ailleurs a besoin de son
propre magasin :

```rust
use rustango::auth::jti_store::JtiStore;
use rustango::tenancy::DbJtiStore;
use std::sync::Arc;

let shared: Arc<dyn JtiStore> = Arc::new(DbJtiStore::new(registry_pool));
let a = JwtLifecycle::new(secret.clone()).with_jti_store(Arc::clone(&shared));
let b = JwtLifecycle::new(secret).with_jti_store(Arc::clone(&shared));

let pair = a.issue_pair(UserId::new(5));
a.revoke(&pair.access).await;
assert!(b.verify_access(&pair.access).await.is_none());   // B voit la révocation de A
```

> `InMemoryJtiStore` est le choix pour un seul processus : il oublie les révocations au redémarrage, et un token
> révoqué là reste accepté sur une autre réplica.

`DbJtiStore::new(pool).with_spent_cache(capacity)` garde en mémoire jusqu'à `capacity` ids lus comme consommés, de
sorte qu'un token révoqué présenté à nouveau ne coûte aucune requête. Un id n'est gardé que tant que sa ligne peut
encore exister (son `exp` plus 5 minutes), et une réponse « non consommé » n'est jamais mise en cache. Le cache est par
processus.

`CacheJtiStore` garde les ids consommés dans un cache partagé par toutes les
répliques, comme Redis : un `add` atomique par id, gardé jusqu'à l'`exp` du
token (plus 5 minutes pour le décalage d'horloge). Utilisez-le quand les
répliques partagent Redis et qu'une écriture dans le registre à chaque refresh
coûte trop. Un cache peut perdre des clés (éviction, redémarrage sans
persistance), et un id perdu est un token révoqué qui redevient valide : gardez
`DbJtiStore` si ce n'est pas acceptable. `CacheJtiStore::new(cache)` range les
ids globalement ; `CacheJtiStore::in_scope(&CacheScope::for_tenant(cache, &tenant))` les range
sous le tenant, et son `purge()` les supprime.

`new` et `in_scope` renvoient `UnfitJtiCache` pour un cache local au
processus : `InMemoryCache` évince des entrées, et un id évincé est un token qui
redevient valide. Configurez Redis avec `maxmemory-policy noeviction` (ou une
politique `volatile-*` avec de la place). Les ids globaux sont rangés sous
`~jti:<id>`, une clé qu'aucune clé de l'application ne peut former.

```rust
use rustango::auth::jti_store::CacheJtiStore;

// Le cache installé avec `rustango::cache::configure_shared` ; `None` sans lui.
let store = CacheJtiStore::shared().expect("a shared cache");
let jwt = JwtLifecycle::new(secret).with_jti_store(Arc::new(store));
```

### Écrire un magasin durable

`JtiStore` est asynchrone (depuis v0.52) : une implémentation durable
tient donc en une requête — pas de vidage en arrière-plan, pas de fenêtre de
convergence pendant laquelle un `jti` révoqué est encore accepté ailleurs. Les
deux méthodes renvoient `JtiFuture<'_, T>` (un future boxé — le trait est utilisé
comme `Arc<dyn JtiStore>`, et un `async fn` natif dans un trait n'est pas
compatible avec les objets dyn) :

```rust
use rustango::auth::jti_store::{JtiFuture, JtiStore, JtiStoreError};

impl JtiStore for PgJtiStore {
    fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move { self.lookup(jti).await.map_err(JtiStoreError::new) })
    }

    fn mark_used<'a>(&'a self, jti: &'a str, exp_unix: i64) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move {
            // Une écriture conditionnelle — atomique et visible aussitôt par chaque réplica.
            // `INSERT … ON CONFLICT DO NOTHING` (ou Redis `SET NX`) ; jamais une lecture suivie d'une écriture.
            self.insert_if_absent(jti, exp_unix).await.map_err(JtiStoreError::new)
        })
    }
}
```

`mark_used` DOIT être atomique : parmi des appelants concurrents pour le même
`jti`, exactement un doit obtenir `true` — une seule écriture conditionnelle
(`INSERT … ON CONFLICT DO NOTHING`, Redis `SET NX`), jamais une lecture suivie
d'une écriture. Sinon la garantie d'usage unique des tokens de rafraîchissement
disparaît. Renvoyez `Err` quand le backend échoue : le framework refuse alors le token, donc une panne ne passe
jamais pour « non révoqué ». Trois autres méthodes ont une valeur par défaut : `any_used` (un appel pour
plusieurs ids ; par défaut il interroge `is_used` pour chacun, donc un magasin en
base devrait le surcharger avec une seule requête), `approx_size`
(`None`, utilisée par `blacklist_size`) et `is_process_local` (`false` ;
renvoyez `true` seulement pour un magasin qui ne partage pas les révocations,
ce qui fait journaliser un avertissement par `JwtAuth::new`).

Comme la vérification consulte le magasin, `verify_access`, `verify_refresh`,
`refresh`, `revoke` et les helpers de token MCP / tenant
(`mcp::verify_agent_token`, `tenancy::auth_routes::JwtAuth::verify_for_tenant`) sont tous
`async`. L'**expiration est vérifiée avant** le magasin : un token expiré ne
coûte donc aucun aller-retour.

---

## Claims personnalisés

Intégrez `roles` / `scope` directement dans le token pour que la
vérification ne nécessite aucune consultation de BD. Les noms que le framework
écrit et auxquels il se fie (`sub`, `exp`, `iat`, `jti`, `typ`, `iss`, `aud`, `tenant`,
`org_id`, `kind`, `pwf`, `sat`, `fam`) sont rejetés avec
`JwtIssueError::ReservedClaim`. Pour lier un token à un tenant, utilisez
`issue_pair_for_tenant(user_id, &tenant, custom)` ou `issue_access_for_tenant` :

```rust
let custom = serde_json::json!({ "roles": ["admin"], "plan": "pro" })
    .as_object().unwrap().clone();
let pair = jwt.issue_pair_with(UserId::new(99), custom)?;

let claims = jwt.verify_access(&pair.access).await.unwrap();
let roles: Vec<String> = claims.get_custom("roles").unwrap();   // ["admin"]
```

Les claims personnalisés survivent à `refresh` (reportés sur la nouvelle paire)
sauf si vous utilisez `refresh_with`.

---

## Notes et limites

- **Sessions vs JWT vs ceci :** un [JWT](auth-jwt.md) simple ne peut pas être
  révoqué ; une [Session](auth-sessions.md) est révocable mais nécessite une
  consultation du magasin à chaque requête ; `JwtLifecycle` est la voie
  intermédiaire — vérification sans état, plus une liste de blocage JTI pour les
  révocations dont vous avez réellement besoin (déconnexion, rotation).
- **Les endpoints HTTP sont cloisonnés par tenant.** `JwtAuth::router()` résout les
  utilisateurs via le contexte du tenant + `rustango_users` ; montez-le dans une
  application `.tenancy()`. Le moteur de tokens (`JwtLifecycle`) lui-même n'a pas
  cette exigence.
- **Associez ceci** au `JwtBackend` de la [chaîne de backends
  d'authentification](auth-backends.md) pour authentifier des routes arbitraires
  à partir de l'en-tête `Authorization: Bearer`.
- **Signature HS256**, plancher de clé de 32 octets — même algorithme et mêmes
  contraintes que le [JWT autonome](auth-jwt.md#modèle-de-sécurité).
- **Les jetons sont de vrais JWT**, donc tout ce qui vérifie un JWT peut vérifier
  ceux-ci : `jwt.io`, la bibliothèque standard de votre plateforme, une passerelle
  d'API, un autre service auquel vous confiez un jeton. Trois segments, un en-tête
  JOSE `{"alg":"HS256","typ":"JWT"}`, signé sur `header.payload`.

  Un jeton en deux segments (la forme d'avant 0.62, sans en-tête) est refusé,
  par `JwtLifecycle` comme par `JwtBackend`.


---

## Voir aussi

- [JWT (autonome)](auth-jwt.md)
- [Backends d'authentification](auth-backends.md)
- [Sessions](auth-sessions.md)
- [Guide de sécurité](security.md)
