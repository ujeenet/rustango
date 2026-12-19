# Flux de compte (réinitialisation, vérification, lien magique)

Les flux dont chaque application a besoin en périphérie de la connexion : **réinitialisation
du mot de passe**, **vérification de l'e-mail** et **connexion par lien magique (sans mot de passe)**.
Tous les trois ont la même forme — envoyer par e-mail à l'utilisateur un lien inviolable et à durée
limitée, puis agir lorsqu'il clique dessus — et **Rustango** les construit sur un même socle :
les **URL signées**. Une URL signée est une URL normale à laquelle est ajoutée une signature HMAC,
de sorte que le serveur peut faire confiance à ses paramètres sans rien stocker.

[![Flux de compte dans Rustango : signed_url::sign ajoute une signature HMAC + une expiration ; les trois flux (réinitialisation du mot de passe, vérification de l'e-mail, lien magique) émettent un lien, l'envoient par e-mail et le vérifient au clic](../img/auth-flows.png)](../img/auth-flows.png)

> **Un terme vous est inconnu ?** *HMAC*, *token*, *expiration* — voir le [glossaire](glossary.md).

> **Source :** `rustango::crypto::signed_url` (`sign`, `verify`, `SignedUrlError`) et
> `rustango::auth::flows` (`PasswordReset`, `EmailVerification`, `MagicLink`,
> `confirm_password_reset_into`) — derrière les fonctionnalités `signed_url` / `auth_flows`
> (dans `batteries`, pas dans l'ensemble par défaut ; la confirmation de réinitialisation nécessite en plus `passwords` + un backend BD).
>
> **Version exécutable :** chaque extrait est copié depuis
> [`auth_flows_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_flows_doc.rs)
> (`cargo test -p rustango --features sqlite --test auth_flows_doc`).

## Table des matières

- [Les URL signées : le socle](#les-url-signées--le-socle)
- [Réinitialisation du mot de passe](#réinitialisation-du-mot-de-passe)
- [Vérification de l'e-mail](#vérification-de-le-mail)
- [Connexion par lien magique](#connexion-par-lien-magique)
- [Tokens à usage unique](#tokens-à-usage-unique)
- [Exemple complet : une seule base de données](#exemple-complet--une-seule-base-de-données)
- [Ce que vous fournissez](#ce-que-vous-fournissez)
- [Voir aussi](#voir-aussi)

---

## Les URL signées : le socle

`sign` ajoute une signature HMAC-SHA256 (et une expiration facultative) sur toute l'URL
avant le fragment : schéma, hôte, chemin et requête. Vérifiez l'URL publique
complète, pas `req.uri()` (sans schéma ni hôte). `verify` la recalcule : altérez un paramètre quelconque, utilisez le mauvais
secret ou laissez-la expirer, et elle échoue.

```rust
use rustango::crypto::signed_url::{sign, verify, SignedUrlError};

let url = "https://app.example.com/files/42?user_id=7";
let signed = sign(url, secret, None);     // None = never expires
assert!(verify(&signed, secret).is_ok());

// Flip any signed byte → InvalidSignature.
let tampered = signed.replace("user_id=7", "user_id=8");
assert_eq!(verify(&tampered, secret), Err(SignedUrlError::InvalidSignature));
```

Ajoutez une TTL et un lien expiré est rejeté (`sign_at` / `verify_at` prennent des secondes unix
explicites pour des tests déterministes) :

```rust
use rustango::crypto::signed_url::{sign_at, verify_at, SignedUrlError};

let signed = sign_at(url, secret, Some(100));         // expires at t=100
assert!(verify_at(&signed, secret, 50).is_ok());      // before → ok
assert_eq!(verify_at(&signed, secret, 1000), Err(SignedUrlError::Expired));
```

La requête est triée avant la signature, l'ordre des paramètres n'a donc pas d'importance. Les
erreurs sont `MissingSignature`, `MalformedSignature`, `InvalidSignature`, `Expired`.

---

## Réinitialisation du mot de passe

Les assistants `auth_flows` enveloppent les URL signées avec une **étiquette de finalité** (pour
qu'un token de réinitialisation ne puisse pas être rejoué comme un lien magique) et encodent
l'identifiant de l'utilisateur. `PasswordReset` fournit aussi un assistant de confirmation qui
vérifie le token et **fait tourner le hash stocké** en un seul appel.

```rust
use std::time::Duration;
use rustango::auth::flows::{LinkScope, PasswordReset, confirm_password_reset};

// The request's tenant (`t: Tenant`): links redeem only in it.
let scope = LinkScope::from(&t);

// 1. User asks to reset → look them up → issue a link → email it.
let url = PasswordReset::issue(
    &scope,
    "https://app.example.com/auth/reset",   // your callback route
    user_id,                                // encoded in the token
    secret,
    Duration::from_secs(3600),              // 1-hour TTL
);
mailer.send(&Email::new().to(addr).subject("Reset your password").body(&url)).await?;

// 2. User clicks + submits a new password → verify + rotate the hash.
let user_id = confirm_password_reset(
    &t, &url, "a-brand-new-strong-password", secret,
).await?;
```

> **Les applications multi-tenant doivent passer `&t`** (le `Tenant`, ou un
> `TenantScope`) à la confirmation, pour que le pool et la portée viennent d'une
> seule valeur. Un lien émis pour une autre portée échoue avec `Err(WrongScope)`.
> `LinkTarget::audience(SingleDb::new(&pool), "app")` et `LinkScope::audience(SingleDb::new(&pool), "app")` sont
> pour les applications à base d'utilisateurs unique.

> **Utilisez cette forme pour `rustango_users`.** Les sessions du framework portent
> une empreinte du hash du mot de passe, donc le nouveau
> hash met fin à toute session émise avant la réinitialisation, y compris celle
> d'un attaquant. Elle horodate aussi `password_changed_at`, qui enregistre le
> changement mais n'est pas ce qui termine les sessions.

L'assistant de confirmation applique la [politique de mots de passe](auth-passwords.md#contrôles-de-robustesse),
hache le nouveau mot de passe avec argon2id et l'écrit — en rejetant les entrées faibles, expirées,
altérées ou au mauvais secret sans toucher à la ligne :

```rust
// valid token + strong pw → hash rotated (starts "$argon2…")
// "12345678"               → Err(WeakPassword), nothing written
// user_id tampered         → Err(InvalidSignature), nothing written
```

C'est le même `passwords::strength_score` que le reste du framework utilise : un mot de passe
refusé à l'inscription ne peut donc pas être défini via une réinitialisation.

> `_into` pointe vers votre propre table/colonnes — un `app_users` de locataire, par
> exemple. Il n'écrit que le hash. Les sessions émises par le framework prennent fin
> avec ce nouveau hash ; une vérification de session écrite par votre application
> doit aussi comparer le hash, ou horodater sa propre colonne dans la même transaction.

### Rendre le lien à usage unique

`confirm_password_reset` n'écrit que tant que `password_changed_at` est plus ancien que le
lien, et met cette colonne à jour. Tout changement de mot de passe, cette réinitialisation
comprise, met donc fin aux liens plus anciens : un rejeu reçoit `Err(Expired)`.

La forme `_into` n'a pas cette colonne : **son lien reste donc
utilisable pendant toute sa TTL** — y compris après le changement du mot de passe. Une copie de
l'e-mail dans une boîte partagée, un message transféré ou un ticket de support où le mail est collé
constitue une prise de contrôle du compte opérationnelle jusqu'à l'expiration du token, à un moment
où l'utilisateur légitime a terminé et n'a aucune raison de se méfier. Deux clics simultanés
peuvent aussi passer tous deux le contrôle de date.

Passez un cache et le token est consommé dès la première utilisation :

```rust
use rustango::auth::flows::confirm_password_reset_single_use;

let user_id = confirm_password_reset_single_use(
    &t, &url, "a-brand-new-strong-password", secret, &cache,
).await?;                      // un rejeu → Err(AuthFlowError::AlreadyUsed)
```

`_single_use_into` prend les mêmes table/colonnes que `_into`. La politique de mots de passe est
vérifiée *avant* la consommation du token : un mot de passe rejeté ne coûte donc pas son lien à
l'utilisateur.

Le marqueur d'utilisation vit dans le cache, pas dans le token — toutes les répliques doivent donc
partager un cache ; deux instances signifient deux listes noires et aucune application.

---

## Vérification de l'e-mail

`EmailVerification` encode à la fois l'identifiant de l'utilisateur **et** l'e-mail, de sorte qu'à
la vérification vous récupérez les deux et pouvez confirmer que l'adresse correspond toujours
(pour attraper les liens envoyés avant un changement d'e-mail). Il n'y a pas d'écriture BD intégrée
ici — vous définissez votre propre colonne « vérifié » :

```rust
use rustango::auth::flows::EmailVerification;

// On signup:
let url = EmailVerification::issue(&scope, callback, user_id, &email, secret, Duration::from_secs(86_400));
mailer.send(&Email::new().to(&email).subject("Confirm your email").body(&url)).await?;

// On click:
let (user_id, email) = EmailVerification::verify(&scope, &url, secret)?;
// → if email still matches the user's current address, mark them verified
```

---

## Connexion par lien magique

`MagicLink` encode uniquement l'e-mail — l'utilisateur clique, vous recherchez le compte et
émettez une [session](auth-sessions.md). Gardez une TTL courte (10–30 min) et rendez-le
**à usage unique** (section suivante), car le lien *est* l'identifiant :

```rust
use rustango::auth::flows::MagicLink;

let url = MagicLink::issue(&scope, callback, &email, secret, Duration::from_secs(900));
mailer.send(&Email::new().to(&email).subject("Your sign-in link").body(&url)).await?;

// On click:
let email = MagicLink::verify_single_use(&scope, &url, secret, &cache).await?;
// → look up the user by email, create a session
```

---

## Tokens à usage unique

`verify` seul ne vérifie que la signature + l'expiration, donc un lien divulgué est rejouable
jusqu'à son expiration. Pour la connexion et la réinitialisation, préférez `verify_single_use(scope, url, secret,
&cache)` — il enregistre la signature du token dans un `Cache` et refuse une deuxième
utilisation :

```rust
// first click  → Ok(email)
// same link reused → Err(AuthFlowError::AlreadyUsed)
```

Adossez-le à un cache **partagé** (Redis) en production, pour qu'un token ne puisse pas être rejoué
contre un réplica différent. La vérification échoue en mode fermé (une erreur de cache ou un `NullCache`
refuse plutôt que de risquer un rejeu). C'est un `Cache::add` atomique ; un `Cache` maison
doit implémenter `add` de façon atomique, comme tous les backends fournis.

---

## Exemple complet : une seule base de données

Les trois flux pour une application à une seule base d'utilisateurs, comme le blog de
[Prise en main, étape 14](getting-started.md#étape-14--inscription-connexion-et-authentification-jwt).
L'exemple utilise le modèle `ApiUser` de cette étape, avec deux colonnes de plus : un `email`
unique et un indicateur `verified`. Ajoutez-les, puis lancez `dbmigrate make` et `dbmigrate apply`.

```rust
#[rustango(max_length = 254, unique)]
pub email: String,

pub verified: bool,
```

Les routes partagent un seul état. `secret` est la clé de votre application, `base` votre adresse
publique, et `cache` doit être partagé par tous les réplicas (voir
[Tokens à usage unique](#tokens-à-usage-unique)).

```rust
use std::time::Duration;

use axum::extract::{OriginalUri, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use rustango::auth::flows::{
    confirm_password_reset_single_use_into, EmailVerification, LinkScope, LinkTarget,
    MagicLink, PasswordReset, SingleDb,
};
use rustango::cache::BoxedCache;
use rustango::email::{BoxedMailer, Email};
use rustango::sql::Pool;
use serde::Deserialize;

#[derive(Clone)]
pub struct AppState {
    pub pool: Pool,
    pub cache: BoxedCache,
    pub mailer: BoxedMailer,
    pub secret: Vec<u8>,
    pub base: String, // "https://app.example.com"
}

impl AppState {
    fn scope(&self) -> LinkScope {
        LinkScope::audience(SingleDb::new(&self.pool), "app")
    }
}

#[derive(Deserialize)]
pub struct EmailBody {
    email: String,
}

#[derive(Deserialize)]
pub struct ResetBody {
    link: String, // le lien complet que l'utilisateur a ouvert
    password: String,
}
```

**La réinitialisation du mot de passe** demande deux routes. La première répond toujours `202`, pour que personne ne sache quels e-mails ont un compte :

```rust
pub async fn request_reset(
    State(s): State<AppState>,
    Json(body): Json<EmailBody>,
) -> StatusCode {
    let user = ApiUser::objects()
        .where_(ApiUser::email.eq(body.email.trim().to_lowercase()))
        .first(&s.pool)
        .await;
    if let Ok(Some(user)) = user {
        let id = user.id.get().copied().unwrap_or_default();
        let link = PasswordReset::issue(
            &s.scope(),
            &format!("{}/auth/reset", s.base), // une page avec le formulaire du nouveau mot de passe
            id,
            &s.secret,
            Duration::from_secs(3600),
        );
        let mail = Email::new()
            .to(user.email.as_str())
            .subject("Reset your password")
            .body(format!("Choose a new password: {link}"));
        let _ = mail.send(&*s.mailer).await; // journalisez l'échec ici ; ne le dites pas à l'appelant
    }
    StatusCode::ACCEPTED
}
```

La page derrière ce lien affiche un formulaire de nouveau mot de passe et envoie à la seconde route
l'adresse sur laquelle elle a été ouverte, avec le nouveau mot de passe. La forme `_single_use_into`
cible votre propre table et consomme le lien dès le premier usage :

```rust
pub async fn confirm_reset(
    State(s): State<AppState>,
    Json(body): Json<ResetBody>,
) -> StatusCode {
    let done = confirm_password_reset_single_use_into(
        LinkTarget::audience(SingleDb::new(&s.pool), "app"),
        &body.link,
        &body.password,
        &s.secret,
        &s.cache,
        "api_users",
        "id",
        "password_hash",
    )
    .await;
    match done {
        Ok(_) => StatusCode::NO_CONTENT,
        // Mot de passe faible : le lien reste valable, demandez-en un meilleur.
        Err(rustango::auth::flows::AuthFlowError::WeakPassword(_)) => StatusCode::UNPROCESSABLE_ENTITY,
        // Expiré, rejoué, falsifié ou pour une autre portée.
        Err(_) => StatusCode::BAD_REQUEST,
    }
}
```

**La vérification de l'e-mail** envoie le lien après l'inscription. Au clic, vérifiez que l'adresse est toujours celle de la ligne, puis posez l'indicateur :

```rust
pub async fn send_verification(s: &AppState, user: &ApiUser) {
    let id = user.id.get().copied().unwrap_or_default();
    let link = EmailVerification::issue(
        &s.scope(),
        &format!("{}/auth/verify", s.base),
        id,
        &user.email,
        &s.secret,
        Duration::from_secs(86_400),
    );
    let mail = Email::new()
        .to(user.email.as_str())
        .subject("Confirm your email")
        .body(format!("Confirm your address: {link}"));
    let _ = mail.send(&*s.mailer).await;
}

pub async fn verify_email(
    State(s): State<AppState>,
    OriginalUri(uri): OriginalUri,
) -> StatusCode {
    // Vérifiez l'URL publique complète, pas seulement le chemin.
    let url = format!("{}{}", s.base, uri);
    let Ok((id, email)) =
        EmailVerification::verify_single_use(&s.scope(), &url, &s.secret, &s.cache).await
    else {
        return StatusCode::BAD_REQUEST;
    };
    // L'e-mail du lien doit encore être celui de la ligne.
    let updated = ApiUser::objects()
        .where_(ApiUser::id.eq(id))
        .where_(ApiUser::email.eq(email))
        .update()
        .set_typed(ApiUser::verified.set(true))
        .execute(&s.pool)
        .await;
    match updated {
        Ok(n) if n > 0 => StatusCode::NO_CONTENT,
        _ => StatusCode::BAD_REQUEST,
    }
}
```

**Le lien magique** a la même forme. Le clic prouve que l'utilisateur possède l'adresse : retrouvez
l'utilisateur et démarrez une session ou un jeton, comme le gestionnaire de connexion de l'étape 14 :

```rust
pub async fn request_magic_link(
    State(s): State<AppState>,
    Json(body): Json<EmailBody>,
) -> StatusCode {
    let email = body.email.trim().to_lowercase();
    if let Ok(Some(_)) = ApiUser::objects()
        .where_(ApiUser::email.eq(email.clone()))
        .first(&s.pool)
        .await
    {
        let link = MagicLink::issue(
            &s.scope(),
            &format!("{}/auth/magic", s.base),
            &email,
            &s.secret,
            Duration::from_secs(900),
        );
        let mail = Email::new()
            .to(email.as_str())
            .subject("Your sign-in link")
            .body(format!("Sign in: {link}"));
        let _ = mail.send(&*s.mailer).await;
    }
    StatusCode::ACCEPTED
}

pub async fn magic_login(
    State(s): State<AppState>,
    OriginalUri(uri): OriginalUri,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let url = format!("{}{}", s.base, uri);
    let email = MagicLink::verify_single_use(&s.scope(), &url, &s.secret, &s.cache)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let user = ApiUser::objects()
        .where_(ApiUser::email.eq(email))
        .first(&s.pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::BAD_REQUEST)?;
    // Émettez ici le jeton ou la session, comme le gestionnaire de connexion de l'étape 14.
    Ok(Json(serde_json::json!({ "username": user.username })))
}
```

Montez-les :

```rust
let app = Router::new()
    .route("/auth/reset-request", post(request_reset))
    .route("/auth/reset", post(confirm_reset))
    .route("/auth/verify", get(verify_email))
    .route("/auth/magic-request", post(request_magic_link))
    .route("/auth/magic", get(magic_login))
    .with_state(state);
```

Les appels de flux de ces routes sont exercés par [`auth_flows_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_flows_doc.rs).

---

## Ce que vous fournissez

Le framework émet/vérifie les tokens et (pour la réinitialisation) écrit le hash ; votre application
fournit le reste :

- Un **secret** (une clé d'application stable ; 32 octets par convention).
- Un **mailer** pour envoyer les liens — `rustango::email` fournit `ConsoleMailer`,
  `FileMailer`, `NullMailer`, `InMemoryMailer` (pratique dans les tests) et, avec la
  feature `email-smtp`, `SmtpMailer`.
- Une **table utilisateur** avec les colonnes dont chaque flux a besoin (e-mail pour la recherche
  vérification/lien magique ; une colonne de hash de mot de passe pour la réinitialisation ; une
  colonne « vérifié » qui vous appartient).
- Les **routes de rappel** qui reçoivent le clic et l'émission de session pour la connexion par
  lien magique.

---

## Voir aussi

- [Mots de passe](auth-passwords.md) — le hachage que la réinitialisation fait tourner.
- [Sessions](auth-sessions.md) — ce que la connexion par lien magique crée en cas de succès.
- [Signature de requête HMAC](auth-hmac.md) — la même primitive HMAC, appliquée aux requêtes API
  plutôt qu'aux URL.
- [Guide de sécurité](security.md) — la liste de durcissement plus large.
