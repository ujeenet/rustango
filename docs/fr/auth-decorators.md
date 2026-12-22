# Décorateurs d'accès

Une fois qu'un utilisateur est authentifié, vous verrouillez les routes.
**Rustango** livre pour cela une famille de **couches**
axum composables : attachez-en une à un routeur et les requêtes anonymes sont
refoulées — redirigées par 302 vers votre page de connexion (flux navigateur) ou
répondues par 401/403 (flux API) — avant même d'atteindre le handler.

[![Décorateurs d'accès : login_required redirige par 302 les navigateurs anonymes vers /login?next=, la famille _or_403 renvoie 401/403 pour les API, superuser_required verrouille par rôle](../img/auth-decorators.png)](../img/auth-decorators.png)

> **Source :** `rustango::auth::decorators` (`login_required`, `login_required_or_401`,
> `user_passes_test`, `superuser_required`, `active_required`,
> `permission_required` + les variantes `_or_403` ; `safe_next`, `extract_next`) —
> les verrous sont derrière la fonctionnalité `tenancy` et ne fonctionnent que
> sous le serveur tenancy (ils lisent l'utilisateur prouvé par `require_auth`, sinon
> l'extracteur `SessionUser`). `safe_next`, `extract_next`, `extract_next_named` et
> `redirect_to_login` n'ont besoin que d'axum.
>
> **Version exécutable :** le comportement de verrouillage est couvert par le
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_decorators.rs)
> testé — `cargo test -p auth_demo --test auth_decorators`.

> **Un terme vous est inconnu ici ?** *middleware/couche*, *extracteur*,
> *401/403* — voir le [glossaire](glossary.md).

> Compagnon d'approfondissement du [guide de sécurité](security.md).

> **Applications tenancy uniquement.** Les verrous admettent l'utilisateur
> qu'une couche d'authentification a prouvé (`require_auth` avec Basic, Bearer
> ou votre propre [backend](auth-backends.md)), sinon l'utilisateur du cookie
> signé `rustango_tenant_session`, lu via l'extracteur `SessionUser`. Le serveur
> tenancy pose ce cookie quand un utilisateur se connecte sur la page de
> connexion du locataire (`/login` par défaut) ou via SSO. Un utilisateur de
> session arrive au handler comme son `Principal`. Les jetons d'agent, les
> sessions d'admin et les cookies d'usurpation ne passent jamais. Les verrous ont
> besoin du contexte de locataire que le serveur tenancy monte, et ne lisent
> **pas** les sessions [`SessionStore`](auth-sessions.md). Dans une application à une seule
> base, ou sur un routeur sans serveur tenancy, chaque requête est anonyme :
> `login_required` redirige vers la page de connexion à chaque fois. Voir
> [Applications mono-base](#applications-mono-base) pour la solution.

---

## Table des matières
- [Démarrage rapide](#démarrage-rapide) · [Verrous navigateur vs API](#verrous-navigateur-vs-api)
- [La famille de verrous](#la-famille-de-verrous) · [Verrous par prédicat et par rôle](#verrous-par-prédicat-et-par-rôle)
- [Verrous de permission](#verrous-de-permission) · [L'aller-retour `?next=`](#laller-retour-next)
- [Applications mono-base](#applications-mono-base) · [Remarques et limites](#remarques-et-limites)

---

## Démarrage rapide

```rust
use rustango::auth::decorators::login_required;

// Scope the gate to a sub-router (the idiomatic shape):
let private = Router::new()
    .route("/profile", get(profile))
    .route("/settings", get(settings))
    .layer(login_required("/login"));      // anonymous → 302 /login?next=...

let app = Router::new()
    .route("/", get(home))                 // public
    .merge(private);
```

Les requêtes anonymes vers `/profile` sont redirigées vers
`/login?next=%2Fprofile` ; une requête authentifiée passe jusqu'au handler.

---

## Verrous navigateur vs API

Le même verrou se présente sous deux formes de réponse. Choisissez selon ce que
l'appelant peut faire de la réponse :

- **Navigateur / HTML** → les verrous de base **redirigent par 302** vers votre
  page de connexion (un humain peut la suivre et se connecter).
- **API JSON** → la famille `_or_403` renvoie des **codes de statut** :
  `401 Unauthorized` pour l'anonyme, `403 Forbidden` pour l'authentifié-mais-non-autorisé
  (un client ne peut pas afficher une page de connexion HTML, et la distinction
  401/403 lui permet de différencier « connectez-vous » de « vous ne pouvez pas
  faire cela »).

```rust
// Browser: redirect to /login
let app = Router::new().route("/dashboard", get(dash)).layer(login_required("/login"));

// API: 401 for anonymous, never a redirect
let api = Router::new().route("/api/me", get(me)).layer(login_required_or_401());
```

---

## La famille de verrous

| Verrou (navigateur, 302) | Variante API (401/403) | Laisse passer |
|---|---|---|
| `login_required(url)` | `login_required_or_401()` | tout utilisateur connecté |
| `active_required(url)` | `active_required_or_403()` | connecté **et** `active` |
| `superuser_required(url)` | `superuser_required_or_403()` | `is_superuser && active` |
| `user_passes_test(url, pred)` | `user_passes_test_or_403(pred)` | prédicat sur le modèle `User` |
| `permission_required(url, codename)` † | `permission_required_or_403(codename)` | détient le codename de permission |
† `permission_required` est la seule barrière de cette colonne qui ne redirige pas systématiquement. Un visiteur **anonyme** obtient le 302 vers `login_url` ; un visiteur connecté mais dépourvu du codename obtient un **403** nu, sans redirection ni corps. Les quatre autres redirigent dans tous les cas d'échec.

Ce sont toutes des couches tower — `.layer(...)`-les sur un routeur ou un
sous-routeur.

---

## Verrous par prédicat et par rôle

`user_passes_test` exécute votre closure contre le modèle `User` résolu, de sorte
que vous pouvez verrouiller sur n'importe quel champ :

```rust
use rustango::auth::decorators::{user_passes_test, superuser_required_or_403};

// Staff-only sub-router (browser):
let staff = Router::new()
    .route("/admin/dashboard", get(dashboard))
    .layer(user_passes_test("/login", |u| u.is_superuser));

// Superuser-only JSON API → 401 anonymous / 403 non-superuser:
let api = Router::new()
    .route("/api/admin/stats", get(stats))
    .layer(superuser_required_or_403());
```

`superuser_required` / `active_required` sont des raccourcis figés pour les
prédicats courants `is_superuser && active` / `active`, afin que les sites
d'appel ne divergent pas silencieusement sur la question de savoir si les comptes
désactivés comptent encore.

---

## Verrous de permission

`permission_required` vérifie un codename de permission contre le moteur de
permissions du locataire (les superutilisateurs le contournent automatiquement).
Il résout en plus l'extracteur `Tenant`, si bien que les routes qui l'utilisent
doivent être montées sous le contexte du locataire :

```rust
use rustango::auth::decorators::permission_required;
use rustango::auth::permissions::ACCESS_ADMIN_CODENAME;

let admin = Router::new()
    .route("/admin", get(dashboard))
    .layer(permission_required("/login", ACCESS_ADMIN_CODENAME));
```

Les deux gardes acceptent aussi une `PermRule` pour plusieurs codenames : l'un
d'eux, ou tous. Une liste vide ne laisse passer personne.

```rust
use rustango::auth::decorators::permission_required_or_403;
use rustango::auth::permissions::PermRule;

let reports = Router::new()
    .route("/reports", get(reports))
    .layer(permission_required_or_403(PermRule::any(&["report.view", "report.edit"])));
```

Une requête lit les codenames de l'appelant une seule fois, quelles que soient
les gardes traversées. Un handler lit le même ensemble avec l'extracteur
`CallerPerms` (`has`, `has_any`, `has_all`).

Hors d'une requête, `has_any_perm(uid, &[..], &pool)` et `has_all_perms` dans
`auth::permissions` prennent une liste et lisent les codenames une seule fois.
Une liste vide donne `false`.

### `Principal`

Le `Principal` de l'extracteur a des champs privés. Construisez-en un avec
`Principal::user(id).superuser(true).tenant(slug)` (`id` est un `UserId`, `slug`
un `TenantSlug`) ou `Principal::admin(id)`, et lisez-le avec `user_id()`,
`is_superuser()`, `tenant_slug()`, `kind()` et `agent_id()`. `PrincipalKind::Agent`
porte l'`AgentId`. `principal.may_access(owner, superuser_sees_all)` dit s'il peut
agir sur une ligne appartenant à `owner` (un `UserId`) : le propriétaire toujours,
un superuser seulement si vous passez `true`.

---

## L'aller-retour `?next=`

`login_required` préserve l'URL initialement demandée dans `?next=` afin que votre
handler de connexion puisse renvoyer l'utilisateur après authentification. **Vous
devez assainir cette valeur** — la réinjecter dans une redirection sans contrôle
est un trou de redirection ouverte (hameçonnage) classique. `safe_next` est le
garde-fou :

```rust
use rustango::auth::decorators::{extract_next, safe_next};

async fn login_post(Query(q): Query<HashMap<String, String>>, /* … */) -> Response {
    // … verify credentials, set the session …
    let dest = extract_next(&q)
        .and_then(|n| safe_next(&n))          // rejects open redirects
        .unwrap_or_else(|| "/".to_owned());
    Redirect::to(&dest).into_response()
}
```

Une URL nue est une `LoginRequiredConfig` avec le champ `next` par défaut. Pour nommer un autre paramètre de requête, passez une configuration à `login_required`, `user_passes_test` ou à toute autre barrière qui redirige :
`LoginRequiredConfig::default().with_login_url("/signin".to_owned()).with_redirect_field("return_to".to_owned())`.
Relisez la valeur avec `extract_next_named(&query, "return_to")`.

`safe_next` n'accepte que les chemins de même origine, relatifs à la racine — il
rejette les URL absolues, les `//host` relatifs au schéma, les variantes à
barre oblique inverse, leurs formes encodées en pourcentage, les caractères de
contrôle et les valeurs vides :

```rust
assert_eq!(safe_next("/dashboard"),            Some("/dashboard".to_owned()));
assert_eq!(safe_next("https://evil.example/x"), None);
assert_eq!(safe_next("//evil.example/x"),       None);   // scheme-relative
assert_eq!(safe_next("%2F%2Fevil.example/x"),   None);   // decodes to //evil
```

---

## Applications mono-base

Aucun verrou prêt à l'emploi n'existe aujourd'hui pour une application sans
tenancy. Utilisez l'une de ces options :

- **Pages du personnel dans l'admin.** L'admin simple a sa propre connexion.
  Appelez `with_session_auth(secret)` sur `rustango::admin::Builder` et chaque
  route de l'admin exige un utilisateur admin connecté. L'admin place la session
  dans la requête sous la forme `Extension<AdminSession>`. Ce verrou ne couvre
  que le routeur de l'admin, pas vos propres routes.
- **Vos propres routes.** Écrivez un petit middleware avec
  `axum::middleware::from_fn` : lisez votre cookie de session, chargez la
  session avec [`SessionStore::load`](auth-sessions.md) et, s'il n'y a pas
  d'utilisateur dedans, renvoyez
  `redirect_to_login(login_url, "next", original_path)`. Dans le handler de
  connexion, lisez `?next=` avec `extract_next` et passez-le par `safe_next`,
  comme montré plus haut. Ces helpers n'ont pas besoin de la fonctionnalité
  `tenancy`. Pour une API avec des jetons au lieu de cookies,
  [Prise en main, étape 14](getting-started.md#étape-14--inscription-connexion-et-authentification-jwt) construit le tout :
  un modèle d'utilisateur, des handlers d'inscription et de connexion et un middleware de jeton Bearer.

---

## Remarques et limites

- **« Connecté » signifie un utilisateur de ce locataire.** Une couche
  d'authentification ([JWT](auth-jwt-api.md), [clés d'API](auth-api-keys.md),
  Basic) l'a prouvé pour ce locataire, ou l'extracteur `SessionUser` a résolu un
  utilisateur actif depuis le cookie `rustango_tenant_session`. Un identifiant
  lié à un autre locataire ou à aucun, et un jeton d'agent, reçoivent `403`,
  même à côté d'un cookie de session. Un cookie d'un autre locataire, un
  cookie expiré, ou un cookie émis avant le dernier changement de mot de passe
  ou la dernière déconnexion compte comme anonyme.
- **L'ordre des couches compte.** `.layer(gate)` protège chaque route ajoutée au
  routeur *avant* elle ; les routes ajoutées après sont publiques. Cantonner le
  verrou à un sous-routeur dédié (la forme du démarrage rapide) évite ce piège.
- **`permission_required` a besoin du contexte du locataire** (il interroge le
  moteur de permissions du locataire) — montez-le sous le locataire ; une route
  sans locataire renvoie une erreur 500.
- Le `?next=` de la redirection est toujours encodé en pourcentage, de sorte que
  le CRLF / fractionnement de réponse ne peut pas fuiter dans l'en-tête
  `Location`.
- Vous écrivez votre propre verrou ? `redirect_to_login(login_url, "next", original)`
  construit le même 302, et `extract_next_named(&q, field)` lit un autre champ que
  `next`.


---

## Voir aussi

- [Backends d'authentification](auth-backends.md)
- [Sessions](auth-sessions.md)
- [Guide de sécurité](security.md)
