# Mots de passe

Stocker un mot de passe, c'est stocker quelque chose qu'un attaquant ne peut pas
inverser même avec toute votre base de données en main. **Rustango** vous offre
cela en deux appels — `hash` à l'entrée, `verify` à la sortie — reposant sur
**argon2id**, le lauréat *memory-hard* de la Password Hashing Competition et le
premier choix actuel de l'OWASP. Vous ne stockez, ne journalisez et ne comparez
jamais le texte en clair.

[![Les mots de passe dans Rustango : hash() produit une chaîne PHC argon2id salée, verify() vérifie une tentative par rapport à celle-ci, et verify_dummy() égalise le temps de connexion](../img/auth-passwords.png)](../img/auth-passwords.png)

> **Source :** `rustango::auth::passwords` (`hash`, `verify`, `verify_dummy`, leurs
> formes `_async`, `Argon2Params`, `needs_rehash`, `strength_score`,
> `StrengthIssue`) — derrière la fonctionnalité `passwords`
> (activée par défaut : la fonctionnalité par défaut `admin` la tire ; aussi dans `batteries`). Les utilisateurs des locataires et les opérateurs
> hachent aussi via ce module, et `generate(length)` crée un mot de passe aléatoire.
>
> **Version exécutable :** chaque extrait ci-dessous est copié depuis l'exemple
> testé [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_passwords.rs)
> — `cargo test -p auth_demo --test auth_passwords`.

> **Un terme vous est inconnu ici ?** *hash*, *salt*, *argon2id*, *chaîne PHC* —
> voir le [glossaire](glossary.md).

> Ceci est l'approfondissement de la section « Hachage et vérification des mots
> de passe » du [guide de sécurité](security.md).

---

## Table des matières
- [Démarrage rapide](#démarrage-rapide) · [Pourquoi argon2id](#pourquoi-argon2id)
- [Hachage à l'inscription](#hachage-à-linscription) · [Vérification à la connexion](#vérification-à-la-connexion)
- [Connexions à temps constant](#connexions-à-temps-constant-énumération-de-comptes) · [Contrôles de robustesse](#contrôles-de-robustesse)
- [Où vit le hash](#où-vit-le-hash) · [Code asynchrone](#code-asynchrone) · [Coût et re-hachage](#coût-et-re-hachage)
- [Remarques et limites](#remarques-et-limites)

---

## Démarrage rapide

```rust
use rustango::auth::passwords::{hash, verify};

// Signup — store the returned PHC string, never the plaintext.
let stored: String = hash("CorrectHorseBatteryStaple!42")?;

// Login — check an attempt against the stored hash.
if verify("CorrectHorseBatteryStaple!42", &stored)? {
    // credentials good
}
```

`hash` renvoie une [chaîne PHC](https://github.com/P-H-C/phc-string-format) — une
ligne auto-descriptive qui embarque l'algorithme, ses paramètres de coût, le sel
aléatoire et l'empreinte :

```text
$argon2id$v=19$m=19456,t=2,p=1$<base64 salt>$<base64 hash>
```

Comme le sel et les paramètres voyagent *à l'intérieur* de la chaîne, `verify` n'a
besoin que de la valeur stockée et de la tentative — il n'y a pas de colonne de
sel séparée à gérer.

---

## Pourquoi argon2id

`hash` utilise **argon2id** avec les valeurs par défaut recommandées par l'OWASP
(m=19 Mio, t=2, p=1). argon2id est *memory-hard* : chaque tentative coûte de la
RAM réelle, ce qui est précisément ce qui émousse les fermes de GPU/ASIC rendant
les hachages rapides (MD5, SHA-256, et même bcrypt à faible coût) vulnérables au
force brute. Deux propriétés comptent pour l'exactitude :

- **Le salage est automatique et propre à chaque hash.** Hacher deux fois le même
  mot de passe produit deux chaînes PHC différentes, si bien que des mots de
  passe identiques n'entrent pas en collision dans votre table et que les
  attaques par tables arc-en-ciel précalculées ne s'appliquent pas.

  ```rust
  let a = hash("same-password-12345")?;
  let b = hash("same-password-12345")?;
  assert_ne!(a, b);                 // different random salt each time
  assert!(verify("same-password-12345", &a)?);
  assert!(verify("same-password-12345", &b)?);
  ```

- **La vérification est à temps constant** dans la comparaison de l'empreinte (le
  `PasswordVerifier` propre à argon2), de sorte qu'une fuite de temps octet par
  octet ne peut pas révéler quelle part d'une tentative était correcte.

---

## Hachage à l'inscription

```rust
use rustango::auth::passwords::{hash, strength_score};

fn create_user(username: &str, plaintext: &str) -> Result<String, String> {
    // Optional: nudge users away from weak choices (see below).
    let issues = strength_score(plaintext);
    if !issues.is_empty() {
        return Err(format!("password too weak: {issues:?}"));
    }
    // Store the PHC string on the user row (e.g. auth_users.password_hash).
    hash(plaintext).map_err(|e| e.to_string())
}
```

---

## Vérification à la connexion

```rust
use rustango::auth::passwords::verify;

// `stored` is the PHC string you saved at signup.
let ok = verify(attempt, &stored)?;
```

`verify` renvoie :
- `Ok(true)` — la tentative correspond.
- `Ok(false)` — elle ne correspond pas.
- `Err(PasswordError::Verify)` — `stored` n'était pas une chaîne PHC valide (une
  colonne corrompue ou tronquée) ; traitez-la comme un échec de connexion, pas
  comme une erreur 500.

### Un handler de connexion complet

Voici le handler `login` de [Prise en main, étape 14](getting-started.md#étape-14--inscription-connexion-et-authentification-jwt), compilé et testé dans l'exemple `getting_started_blog`. Il freine les échecs avec `login_throttle`, lance `verify_dummy_async` pour un utilisateur inconnu, renvoie le même `401` pour un utilisateur inconnu et un mauvais mot de passe, et rend un JWT de 15 minutes. Les petites fonctions d'aide qu'il appelle (`normalize`, `server_error`, `bad_credentials`, `jwt_secret`) et les types `ApiUser`, `Credentials` et `TokenResponse` se trouvent dans le même fichier là-bas.

```rust
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rustango::auth::jwt::{self, Claims};
use rustango::auth::login_throttle::{self, ClientIp, LoginRefused, LoginScope};
use rustango::auth::passwords::{self, PasswordError};
use rustango::prelude::*;
use rustango::sql::Pool;

/// `POST /api/login` — check the password and hand out a short-lived token.
pub async fn login(
    State(pool): State<Pool>,
    ip: ClientIp,
    Json(body): Json<Credentials>,
) -> Result<Json<TokenResponse>, Response> {
    // First: with no valid key every login is a 500, right password or not.
    let secret = jwt_secret().map_err(IntoResponse::into_response)?;
    let username = normalize(&body.username);

    // Before any lookup: 429 once this IP (or everyone) failed too often.
    // `Sso(name)`: its own total limit, a per-IP limit shared with SSO sign-ins, no account lock.
    let scope = LoginScope::Sso("blog-api".to_owned());
    let attempt = login_throttle::shared()
        .begin(&scope, &ip, &username)
        .await
        .map_err(IntoResponse::into_response)?;

    let found = ApiUser::objects()
        .where_(ApiUser::username.eq(username))
        .first(&pool)
        .await
        .map_err(|e| server_error(e).into_response())?;

    let Some(user) = found else {
        // Do the same slow work as a real check, so timing does not reveal the name is unknown.
        if passwords::verify_dummy_async(&body.password).await.is_err() {
            return Err(LoginRefused::Busy.into_response()); // 503: no hashing slot free
        }
        attempt.failed().await;
        return Err(bad_credentials().into_response());
    };
    let password_ok = match passwords::verify_async(&body.password, &user.password_hash).await {
        Ok(ok) => ok,
        Err(PasswordError::Busy) => return Err(LoginRefused::Busy.into_response()),
        // A corrupt stored hash counts as a wrong password, not a server error.
        Err(_) => false,
    };
    if !password_ok {
        attempt.failed().await;
        return Err(bad_credentials().into_response());
    }
    attempt.succeeded().await;

    let id = user.id.get().copied().unwrap_or_default();
    let claims = Claims::new(id.to_string()).ttl(TOKEN_TTL); // subject = user id
    let access_token =
        jwt::encode(&claims, &secret).map_err(|e| server_error(e).into_response())?;
    Ok(Json(TokenResponse {
        access_token,
        token_type: "Bearer",
        expires_in: TOKEN_TTL.as_secs(),
    }))
}
```

---

## Connexions à temps constant (énumération de comptes)

Si votre connexion n'exécute le coûteux `verify` **que** lorsque le nom
d'utilisateur existe, un nom d'utilisateur inconnu renvoie une réponse
sensiblement plus rapide qu'un vrai — et cet écart de temps permet à un attaquant
d'énumérer les comptes valides. `verify_dummy` le comble : appelez-le sur la
branche utilisateur-introuvable (et compte-inactif) pour que chaque connexion
consacre le travail d'un `verify` argon2, quoi qu'il arrive.

```rust
use rustango::auth::passwords::{verify, verify_dummy};

let row = users::find_by_username(username).await?;
let authenticated = match row {
    Some(u) if u.is_active => verify(attempt, &u.password_hash)?,
    _ => {
        verify_dummy(attempt); // burn the same work, then fail
        false
    }
};
```

---

## Contrôles de robustesse

`strength_score` renvoie un `Vec<StrengthIssue>` — vide signifie « suffisamment
bon ». C'est une heuristique intentionnellement légère destinée à *encourager*
les utilisateurs, et non un verrou de politique stricte ; associez-la à une
vérification par liste de fuites (HIBP / pwned-passwords) pour les déploiements
sérieux.

```rust
use rustango::auth::passwords::{strength_score, StrengthIssue};

assert!(strength_score("Tr0ub4dor&3-CorrectBattery").is_empty());
assert!(strength_score("password123").contains(&StrengthIssue::KnownWeak));
assert!(strength_score("short").contains(&StrengthIssue::TooShort));
```

| `StrengthIssue` | Déclenché quand |
|---|---|
| `TooShort` | moins de 12 caractères |
| `NoDigitsOrSymbols` | lettres uniquement — aucun chiffre ni symbole |
| `NoVariety` | uniquement des lettres minuscules |
| `KnownWeak` | correspond à la petite liste intégrée de mots de passe faibles (insensible à la casse) |

---

## Où vit le hash

La chaîne PHC n'est qu'une colonne `String` sur le modèle de compte que vous
possédez. Dans l'exemple [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/src/models.rs) :

```rust
#[derive(Model, Clone, Debug)]
#[rustango(table = "auth_users", display = "username")]
pub struct User {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 150, unique)]
    pub username: String,
    #[rustango(max_length = 254)]
    pub email: String,
    #[rustango(max_length = 255)]      // PHC strings are ~95 chars at these params
    pub password_hash: String,
    pub is_active: bool,
    pub is_superuser: bool,
}
```

Une fois l'utilisateur authentifié, passez le relais à une
[session](auth-sessions.md) (pour les applications navigateur) ou émettez un
[JWT](auth-jwt.md) (pour les API).

---

## Code asynchrone

`hash`, `verify` et `verify_dummy` sont bloquants : un appel argon2 occupe un
worker du runtime pendant tout le hachage. Dans un handler, appelez plutôt
`hash_async`, `verify_async` et `verify_dummy_async`. Ils tournent sur le pool
bloquant, au plus un job par CPU à la fois.

Un job attend jusqu'à `hash_wait()` une place libre (5 s par défaut,
`DEFAULT_HASH_WAIT`), puis échoue avec `PasswordError::Busy`. Répondez par un
503, le même pour un utilisateur connu et un inconnu. Réglez l'attente avec
`[auth] hash_wait_ms` ou `configure_hash_wait(duration)` au démarrage. Les clés `[auth]` sont appliquées par `manage::Cli` quand il charge les réglages ; une app qui construit `server::Builder` sans lui appelle plutôt les fonctions.

---

## Coût et re-hachage

Les nouveaux hachages utilisent `argon2_params()`, par défaut
`Argon2Params::DEFAULT` (m=19456 KiB, t=2, p=1). Augmentez-le avec
`[auth] argon2_memory_kib`, `argon2_iterations` et `argon2_parallelism`, ou
appelez `configure_argon2(Argon2Params::new(m, t, p)?)` au démarrage ; une valeur
fixée dans le code l'emporte sur les réglages, et les clés ne s'appliquent que via `manage::Cli`. `Argon2Params::new` refuse une
combinaison qu'argon2 rejette.

Les anciens hachages se vérifient toujours, car leur coût vit dans la chaîne
PHC. `needs_rehash(&stored)` vaut `true` quand un hachage est plus faible que le
coût actuel (ou n'est pas argon2id v19). Après une connexion réussie :

- `rehash_async(attempt, &stored)` renvoie un nouveau hachage quand il est dû, sinon `None`.
- `upgrade_stored_hash(&pool, Model::SCHEMA, id, attempt, &stored)` l'enregistre
  aussi dans la colonne `password_hash` de la ligne, mais seulement si cette
  colonne contient encore `stored`, et renvoie le hachage désormais en vigueur.

### Faire migrer les utilisateurs depuis un ancien format de hash

Une base d'utilisateurs avec des hashes bcrypt ou pbkdf2 passe à argon2id à la connexion, sans réinitialisation. Implémentez `PasswordHasher` pour l'ancien format (`algorithm`, `hash`, `verify`, `identify`, et `needs_rehash` si son coût peut être trop faible) et placez-le après `Argon2idHasher` dans une `PasswordHasherChain`. Installez la chaîne une fois au démarrage avec `Cli::password_hashers(chain)`, ou `auth::password_hashers::configure_password_hashers(chain)` dans le code.

- Le premier hasher écrit chaque nouveau hash et produit chaque mise à niveau, il doit donc être argon2id : `configure_password_hashers` panique sinon. Il renvoie `false` et garde la première chaîne si une est déjà installée ; `Cli::password_hashers` journalise alors un avertissement.
- `verify` utilise le premier hasher qui reconnaît le hash stocké. Quand ce n'est pas le premier, ou que le premier trouve son hash sous le coût actuel, une correspondance apporte un nouveau hash argon2id à stocker.
- Chaque connexion par mot de passe intégrée (tenant, admin du tenant, console opérateur, admin, JWT et HTTP Basic) vérifie via la chaîne et stocke cette mise à niveau après une connexion réussie. Sans chaîne installée, c'est `Argon2idHasher` seul.
- Pour votre propre connexion, `auth::passwords::verify_login(password, &stored).await?` exécute la chaîne sur la file de hachage et renvoie un `VerifyOutcome` : `Match { needs_rehash: Some(new_hash) }` porte le hash à stocker. Un hash qu'aucun hasher ne lit donne `PasswordError::Verify`.

---

## Remarques et limites

- **Ne jamais** stocker, journaliser ni comparer avec `==` le texte en clair.
  `hash` → stocker ; `verify` → vérifier. C'est tout le contrat.
- **Les paramètres de coût valent par défaut le plancher de l'OWASP.** Les
  augmenter plus tard est sûr — les anciens hachages se vérifient toujours (leurs
  paramètres vivent dans la chaîne PHC), et
  [`upgrade_stored_hash`](#coût-et-re-hachage) re-hache à la prochaine connexion
  réussie.
- `strength_score` est une heuristique, pas un moteur de politique — elle ne
  détectera pas `Summer2024!`. Superposez une recherche par liste de fuites pour
  une vraie application de la robustesse.
- Les applications multi-locataires utilisant le magasin d'utilisateurs du
  framework passent par ce même module : utilisateurs et opérateurs stockent les mêmes hachages argon2id.


---

## Voir aussi

- [Sessions](auth-sessions.md)
- [Flux de compte](auth-flows.md)
- [Backends d'authentification](auth-backends.md)
- [Guide de sécurité](security.md)
