# Backends d'authentification

Un **backend d'authentification** répond à une seule question : *étant donné une
requête entrante, qui est l'utilisateur ?* **Rustango** vous permet d'en empiler
plusieurs — HTTP Basic, clé d'API, JWT — dans une chaîne que le middleware
d'authentification essaie dans l'ordre, de sorte qu'une même application peut
accepter humains et machines sur les mêmes routes. La chaîne n'est qu'une
liste de configuration, câblée à axum. Associez-la à
`require_auth` / `require_perm` pour verrouiller les routes et à l'extracteur
`CurrentUser` pour lire le résultat.

[![Les backends d'authentification dans Rustango : une requête traverse une chaîne de backends (ModelBackend, ApiKeyBackend, JwtBackend) ; le premier à reconnaître l'identifiant l'emporte et injecte CurrentUser, puis require_perm vérifie un codename](../img/auth-backends.png)](../img/auth-backends.png)

> **Un terme vous est inconnu ici ?** *Backend*, *middleware*, *extracteur*,
> *codename de permission* — voir le [glossaire](glossary.md).

> **Source :** `rustango::tenancy::auth_backends` (`AuthBackend`, `ModelBackend`,
> `ApiKeyBackend`, `JwtBackend`, `AuthError`) et
> `rustango::tenancy::RouterAuthExt`, `rustango::auth::{AuthenticatedUser, CurrentUser}` — derrière la fonctionnalité
> `tenancy`.
>
> **Version exécutable :** chaque extrait est copié depuis
> [`auth_backends_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_backends_doc.rs)
> (`cargo test -p rustango --features sqlite,tenancy --test auth_backends_doc`).

## Table des matières

- [La chaîne](#la-chaîne) · [Les backends intégrés](#les-backends-intégrés)
- [Verrouiller les routes : require_auth](#verrouiller-les-routes--require_auth)
- [Lire l'utilisateur : CurrentUser](#lire-lutilisateur--currentuser)
- [Permissions : require_perm](#permissions--require_perm)
- [Voir aussi](#voir-aussi)

---

## La chaîne

Vous passez à `require_auth` un `Vec<Arc<dyn AuthBackend>>`. À chaque requête, le
middleware les essaie **dans l'ordre** :

- le **premier** backend qui reconnaît l'identifiant l'emporte (renvoie
  l'utilisateur) ;
- un backend qui ne le reconnaît pas renvoie « aucun » et le suivant est essayé ;
- si un backend échoue durement, la chaîne s'arrête avec cette erreur : un
  compte inactif avec un identifiant *valide* donne `403`, un verrouillage `429`
  (ou `503` si le hachage des mots de passe est saturé), un jeton invalide `401` ;
- si aucun ne correspond, la requête reçoit un `401` (avec `require_auth`) ou
  poursuit de manière anonyme (avec `optional_auth`).

```rust
use std::sync::Arc;
use rustango::tenancy::auth_backends::{ApiKeyBackend, AuthBackend, ModelBackend};

let backends: Vec<Arc<dyn AuthBackend>> = vec![
    Arc::new(ModelBackend),    // HTTP Basic  → humans
    Arc::new(ApiKeyBackend),   // Bearer key  → machines
];
```

---

## Les backends intégrés

| Backend | Identifiant qu'il lit | Identifie un utilisateur par |
|---|---|---|
| `ModelBackend` | `Authorization: Basic <base64(user:pass)>` | nom d'utilisateur + vérification du mot de passe argon2id contre `rustango_users` |
| `ApiKeyBackend` | `Authorization: Bearer <prefix.secret>` | la table `rustango_api_keys` (voir [Clés d'API](auth-api-keys.md)) |
| `JwtBackend` | `Authorization: Bearer <jwt>` | un jeton HS256 signé (voir [JWT](auth-jwt.md)) |

`ApiKeyBackend` et `JwtBackend` lisent tous deux `Bearer` et lèvent l'ambiguïté
par la forme (le premier segment séparé par un point d'une clé d'API fait
exactement 8 caractères). Une valeur `Bearer` qui a la forme d'un JWT mais
échoue à la vérification est un `401` ferme, pas un passage au backend suivant.
`ModelBackend` compte les mots de passe faux par tenant, IP et nom d'utilisateur ;
des essais répétés reçoivent `429`. Construisez `JwtBackend` avec un secret d'**au moins 32
octets** (il prend un `SessionSecret` ; `SessionSecret::try_from(bytes)` refuse une clé plus courte) :

```rust
use rustango::auth::signed_cookie::SessionSecret;
use rustango::tenancy::auth_backends::JwtBackend;

let backends: Vec<Arc<dyn AuthBackend>> = vec![
    Arc::new(ModelBackend),
    Arc::new(JwtBackend::new(SessionSecret::try_from(jwt_key_bytes)?)),
];
```

Sur une route de tenant, les claims `tenant` et `org_id` du token doivent correspondre au tenant résolu, et
les tokens d'agent MCP (claim `kind`) sont refusés. Émettez avec le login `JwtAuth` ou
`JwtBackend::issue_for_tenant` ; les tokens de `issue` ne valent que sans tenant résolu.
Juste après un logout-all, émettez avec `issue_for_user` / `issue_for_tenant_user` :
un token de `issue` de cette seconde est refusé.

`JwtBackend` accepte les tokens d'accès émis par `JwtLifecycle` et refuse ses
tokens de rafraîchissement — les deux sont identiques sur le fil à `typ` près,
donc un token de rafraîchissement présenté comme bearer serait une
authentification valant des jours au lieu de quelques minutes. Ses tokens portent
`iat` : ils prennent donc fin aussi au logout-all et au changement de mot de passe ;
pour une route de tenant, émettez-les avec `issue_pair_for_tenant`. Juste après un
logout-all, émettez avec `issue_pair_for_user` / `issue_pair_for_tenant_user`. Un token sans
`iat` est refusé.

**La révocation est active par défaut.** Comme un `JwtLifecycle` par défaut,
`JwtBackend` consulte le registre du contexte de tenant de la requête (un `EXISTS`
indexé par token avec `jti`) : un token révoqué par `/api/auth/logout` est refusé
aussitôt. Hors d'une requête de tenant, tout token avec `jti` est refusé tant que vous
ne passez pas de magasin, qui doit être celui du cycle de vie :

```rust
use rustango::auth::jti_store::JtiStore;
use rustango::tenancy::DbJtiStore;

let shared: Arc<dyn JtiStore> = Arc::new(DbJtiStore::new(registry_pool));
let lifecycle = JwtLifecycle::new(secret.clone()).with_jti_store(Arc::clone(&shared));
let backend = JwtBackend::new(secret).with_jti_store(Arc::clone(&shared));
```

Ce doit être le *même* magasin. En câbler deux a l'air configuré et n'applique
rien : la déconnexion écrit dans l'un et la vérification lit l'autre. Voir
[révocation et le magasin de JTI](auth-jwt-api.md#révocation-et-le-magasin-de-jti).

Écrivez un backend personnalisé en implémentant le trait (une seule méthode async
qui inspecte les `Parts` de la requête et renvoie `Option<AuthenticatedUser>`) :

```rust
use async_trait::async_trait;   // add `async-trait` to your Cargo.toml
use axum::http::request::Parts;
use rustango::sql::Pool;
use rustango::auth::AuthenticatedUser;
use rustango::tenancy::auth_backends::{AuthBackend, AuthError};

struct HeaderBackend;

#[async_trait]
impl AuthBackend for HeaderBackend {
    async fn authenticate(&self, parts: &Parts, _pool: &Pool)
        -> Result<Option<AuthenticatedUser>, AuthError>
    {
        // ...inspect parts.headers, return Some(AuthenticatedUser::new(id, username)) or Ok(None)
        Ok(None)
    }
}
```

---

## Verrouiller les routes : require_auth

`RouterAuthExt` ajoute le middleware. `require_auth` rejette les requêtes
anonymes avec un `401` ; `optional_auth` les laisse passer (de sorte qu'un
handler peut se ramifier selon connecté ou non) :

```rust
use rustango::tenancy::RouterAuthExt;

let app = Router::new()
    .route("/profile", get(profile))
    .require_auth(backends);           // 401 if no backend matches
```

Le pool de base de données vient du tenant résolu pour **chaque requête** : l'identifiant d'un tenant n'authentifie jamais sur un autre. Montez la couche tenancy à l'extérieur de celles-ci. Sans contexte de tenant dans les extensions de la requête, elles échouent en mode fermé avec un `500` plutôt que de deviner une base.

Comportement vérifié :

```rust
// no credentials               → 401
// Basic alice:<correct>        → 200
// Basic alice:<wrong>          → 401   (no backend accepted; no enumeration)
// Bearer <valid api key>       → 200
```

---

## Lire l'utilisateur : CurrentUser

Les handlers lisent l'utilisateur authentifié avec l'extracteur `CurrentUser`.
Il est infaillible — `Some(user)` lorsqu'un backend en a résolu un, `None` sinon :

```rust
use rustango::auth::CurrentUser;

async fn profile(CurrentUser(user): CurrentUser) -> Response {
    match user {
        Some(u) => format!("hello {}", u.username()).into_response(),
        None    => StatusCode::UNAUTHORIZED.into_response(),
    }
}
```

> **Piège :** parce que `CurrentUser` est infaillible, oublier `require_auth` ne
> provoque pas d'échec de compilation — chaque requête voit simplement `None`.
> Derrière `require_auth`, les requêtes anonymes reçoivent déjà un `401`, donc
> `user` y est toujours `Some`.

---

## Permissions : require_perm

`require_perm` verrouille une route sur un **codename** de permission
(`{table}.{action}`, par ex. `post.add`). Appliquez-le au sous-routeur interne et
`require_auth` à l'externe, afin que l'utilisateur soit résolu *avant* que la
permission ne soit vérifiée :

```rust
let admin = Router::new()
    .route("/admin", get(admin_only))
    .require_perm("post.add");     // inner: needs the codename

let app = Router::new()
    .route("/profile", get(profile))
    .merge(admin)
    .require_auth(backends);       // outer: resolves the user first
```

```rust
// alice (granted post.add)   → /admin 200
// bob   (authed, no grant)   → /admin 403
// anonymous                  → /admin 401   (auth runs first)
```

Résolution : un **superutilisateur** (actif) passe tout ; un utilisateur
**désactivé** est refusé même avec des octrois ; une surcharge explicite par
utilisateur l'emporte sur les octrois de rôle ; sinon, tout rôle détenu par
l'utilisateur qui octroie le codename passe. Octroyez avec
`set_user_perm` / les rôles via `create_role` + `assign_role`, tous
dans `rustango::auth::permissions` (les tables de permissions sont créées par
`ensure_tables`). Ils prennent un `UserId` / `RoleId` typé, pas un `i64` :

```rust
use rustango::auth::permissions::{assign_role, create_role, set_user_perm, Grantor, RoleId, UserId};

let editor: RoleId = create_role("editor", "", &pool).await?;
assign_role(Grantor::System, user.user_id()?, editor, &pool).await?;
set_user_perm(Grantor::System, UserId::new(42), "post.add", true, &pool).await?;
```

### Qui accorde

Le premier argument de chaque aide d'octroi est un `Grantor` :
`grant_role_perm`, `revoke_role_perm`, `assign_role`, `remove_role`,
`set_user_perm`, `clear_user_perm`, leurs formes `_for_model`, et
`assign_role_tx` / `remove_role_tx` (ces deux-là prennent d'abord `tx`, puis le
grantor).

- `Grantor::System` est du code d'app, un seed ou un job. Il est de confiance et n'est pas vérifié.
- `Grantor::User(id)` est un utilisateur connecté qui agit par votre code. Un superuser passe. Tout autre n'accorde ou ne retire que les codenames qu'il détient, n'assigne que des rôles dont il détient tous les codenames, et ne change jamais ses propres rôles ou droits.

Un changement refusé renvoie `TenancyError::GrantRefused(GrantRefusal)`. Les
variantes de `GrantRefusal` sont `NotHeld { codename }`, `OwnGrants`,
`Unidentified`, `Managed { name }`, `Unmanaged { name }`, `ManagedElsewhere`
(une source de l'app remplace les tables du framework) et `UnknownCodename { codename }`
(aucun modèle ni vue de l'admin ne l'a). L'admin applique la
même règle et répond 403 (`AdminError::GrantRefused`).

```rust
use rustango::auth::permissions::{assign_role, Grantor};
use rustango::tenancy::TenancyError;

match assign_role(Grantor::User(acting_user), target, role, &pool).await {
    Err(TenancyError::GrantRefused(why)) => eprintln!("refused: {why}"),
    other => other?,
}
```

`assign_role_tx` et `remove_role_tx` renvoient `TenancyError`, comme les autres
fonctions de permission. Utilisez-les pour changer un rôle dans votre propre transaction.

Chaque changement de rôle, de permission de rôle, de rôle d'utilisateur ou de
permission d'utilisateur écrit une ligne d'audit dans la même transaction. La
ligne nomme le grantor. `ensure_tables` crée aussi la table d'audit.

### Rôles gérés

Un rôle a un drapeau `managed`. `create_role`, `get_or_create_role` et le verbe
`create-role` créent des rôles gérés. `get_or_create_role` et les mappings de
rôles SSO n'utilisent un rôle par son nom que s'il est géré. Un rôle non géré
portant ce nom est refusé avec `GrantRefusal::Unmanaged`, car n'importe quel
utilisateur de l'admin peut l'avoir créé. Seul un superuser peut créer,
renommer, supprimer ou modifier un rôle géré dans l'admin.

Les rôles créés avant 0.95.0 ne sont pas gérés. Adoptez une fois, après
`migrate`, chaque rôle que vos seeds ou mappings SSO nomment :

```rust
use rustango::auth::permissions::adopt_role;

let editor: RoleId = adopt_role("editor", &pool).await?;
```

`adopt_role` renvoie `TenancyError::Validation` quand aucun rôle ne porte ce
nom. La forme CLI est `manage adopt-role <tenant> <name>` ; voir [manage](manage.md).

### Permissions depuis vos propres tables

Une app qui a ses propres tables de rôles peut laisser le moteur les lire, sans
copie. Implémentez `PermissionSource` et passez-le à `Cli::with_grant_source`,
ou appelez `set_grant_source` avant toute lecture de permission :

```rust
use rustango::auth::permissions::{GrantQuery, GrantSource, PermissionSource};
use rustango::tenancy::TenancyError;

struct AppGrants;

#[async_trait::async_trait]
impl PermissionSource for AppGrants {
    async fn codenames(&self, q: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError> {
        let rows = AppGrant::objects()
            .filter("user_id", q.user().get())
            .fetch(q.pool())
            .await?;
        Ok(rows.into_iter().map(|g| g.codename).collect())
    }
}

Cli::new().with_grant_source(GrantSource::replace(AppGrants)).run().await?;
```

- `GrantSource::replace` : seule la source compte. Les fonctions d'attribution,
  les tables d'attribution dans l'admin et les commandes de rôles refusent avec
  `GrantRefusal::ManagedElsewhere`. Les réglages de rôles SSO
  (`default_roles`, `role_map`, `role_claims`, `allowed_roles`) et les règles
  d'atterrissage par rôle sont refusés à l'enregistrement ; `check --deploy` signale
  les anciens. Il nomme aussi chaque tenant dont les tables
  d'attribution du framework ont encore des lignes ;
  `clear-builtin-grants <tenant>` (sans tenant sur une base unique) les vide.
- `GrantSource::alongside` : les tables du framework et la source comptent
  toutes les deux. Un refus par utilisateur du framework gagne toujours. Un
  utilisateur peut accorder ce que la source lui accorde ; `assign_role_tx` /
  `remove_role_tx` ne comptent que les tables du framework.

Dans les deux modes :

- Lisez seulement depuis `q.pool()`, le pool du tenant. Gardez la table
  d'attribution de l'app dans chaque tenant, jamais dans une table d'alias
  partagée : un `UserId` n'est valable que dans son tenant.
- Un utilisateur inactif n'a rien, et la source n'est pas interrogée. Le
  superuser vient de `rustango_users.is_superuser`, jamais de la source.
- Une erreur de la source n'autorise jamais : les gates répondent 503.
- Définissez-la une fois, avant la première lecture de permission. Les appels
  suivants renvoient `GrantSourceError::AfterFirstRead` ou `AlreadySet`.
- Le personnel admin (`admin-staff`) utilise toujours ses propres tables.
- `TwoTenants::assert_source_is_tenant_scoped` vérifie qu'une source lit le pool reçu.
- Une source lente retient sa requête ; montez `middleware::request_timeout` pour la borner.

**Erreurs.** Une erreur SQL se convertit en `TenancyError` avec `?`. Enveloppez
tout autre échec (un cache, LDAP, HTTP) en
`TenancyError::PermissionSource(PermissionSourceError::new(e))`. Dans les deux cas
le contrôle échoue fermé.

**Tenancy.** En mode base, `q.pool()` est la base propre du tenant. En mode
schéma, c'est le pool du tenant, dont le rôle de login ne peut pas lire les
tables du registre ; une source qui en lit une échoue donc fermé. Sur une base
unique (sans tenancy), c'est le pool de l'app.

**Backends.** La source fonctionne de la même façon sur PostgreSQL, MySQL et
SQLite. Ses codenames se comparent exactement, quelle que soit la collation de la colonne.

### Vérifier plusieurs codenames

`has_perm` vérifie un codename. `has_any_perm(uid, &["a", "b"], &pool)` et
`has_all_perms(uid, &[..], &pool)` en vérifient plusieurs ; une liste vide donne
`false`. Tous partagent une seule lecture des codenames de l'utilisateur par
requête. Les codenames se comparent exactement sur chaque backend, MySQL
compris : gardez chacun dans une seule graphie.

`ViewSet` et les vues de template lisent le même utilisateur pour leurs
codenames, mais seulement sur `tenant_router`. Sur un `.router(..)` à pool fixe,
ils refusent l'utilisateur résolu par ces backends (`403`) : ce pool ne contient les utilisateurs d'aucun tenant.

---

## Voir aussi

- [Clés d'API](auth-api-keys.md) et [JWT](auth-jwt.md) — les identifiants que
  `ApiKeyBackend` / `JwtBackend` consomment.
- [Mots de passe](auth-passwords.md) — le hachage contre lequel `ModelBackend`
  vérifie.
- [Décorateurs d'accès](auth-decorators.md) — verrouillage par handler
  `login_required` / `permission_required`, l'alternative de style décorateur à
  `require_auth`/`require_perm`.
- [Sessions](auth-sessions.md) — authentification par cookie pour les
  navigateurs.
