# JWT (autonome)

Un JSON Web Token est un identifiant **sans état** : une chaîne signée et
autonome que le client envoie à chaque requête, et que votre serveur vérifie
avec un secret — sans consultation de base de données ni de cache à chaque
requête. Le module `rustango::auth::jwt` de **Rustango** est la brique minimale :
`encode` pour signer des claims, `decode` pour les vérifier et les relire,
HS256 en interne.

[![JWT autonome dans Rustango : les Claims portent des champs sub/exp/personnalisés, encode() signe avec un secret partagé, decode() vérifie la signature + l'expiration](../img/auth-jwt.png)](../img/auth-jwt.png)

> **Source :** `rustango::auth::jwt` (`Claims`, `encode`, `decode`, `decode_at`,
> `decode_with`, `Validation`, `decode_allowing_no_exp`, `decode_unverified`,
> `encode_claims`, `decode_claims`, `JwtError`) — derrière la fonctionnalité `jwt` (dans `batteries`,
> pas dans l'ensemble par défaut). Pour une **API** access+refresh clé en main avec révocation, voir
> [API d'authentification JWT](auth-jwt-api.md).
> RS256 / ES256 / EdDSA (`PublicKey`, `PrivateKey`, `encode_with_key`, `decode_with_key`) sont
> derrière `jwt-asym`, et `Jwks` derrière `jwt-jwks` ; aucun n'est dans `batteries`.
>
> **Version exécutable :** les extraits sont copiés depuis le test
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_jwt.rs) —
> `cargo test -p auth_demo --test auth_jwt`. Les extraits à paire de clés :
> `cargo test -p rustango --features jwt-jwks --test auth_jwt_asym_doc`.

> **Un terme vous est inconnu ?** *JWT*, *claims*, *sans état*, *secret* — voir le
> [glossaire](glossary.md).

> Complément approfondi de la section « Émettre et rafraîchir des JWT » du
> [Guide de sécurité](security.md).

---

## Table des matières
- [Démarrage rapide](#démarrage-rapide) · [Quand l'utiliser](#quand-utiliser-un-jwt-autonome)
- [Construire des claims](#construire-des-claims) · [Vérifier](#vérifier-un-token)
- [Modèle de sécurité](#modèle-de-sécurité) — à lire · [Clés publiques et JWKS](#clés-publiques-et-jwks)
- [Inspecter sans faire confiance](#inspecter-sans-vérifier)
- [Notes et limites](#notes-et-limites)

---

## Démarrage rapide

```rust
use rustango::auth::jwt::{Claims, encode, decode};
use std::time::Duration;

// HS256 est symétrique — le même secret signe et vérifie. Doit faire >= 32 octets.
let secret = b"a-shared-signing-secret-at-least-32-bytes!!";

let mut claims = Claims::new("user-42").ttl(Duration::from_secs(900));
claims.set("roles", vec!["editor", "author"]);

let token = encode(&claims, secret)?;        // header.payload.signature

let verified = decode(&token, secret)?;       // vérifie la signature + exp/nbf
assert_eq!(verified.subject(), Some("user-42"));
let roles: Vec<String> = verified.get("roles").unwrap();
```

---

## Quand utiliser un JWT autonome

Optez pour `rustango::auth::jwt` quand vous voulez un simple token signé et que vous
gérerez le cycle de vie vous-même :

- **Liens magiques / tokens à usage unique** — quelques claims (id utilisateur,
  finalité, `exp` court).
  Voir [Liens magiques et flux d'authentification](auth-flows.md).
- **Tokens bearer de service à service** (le pendant JWT de la [signature de
  requêtes HMAC](auth-hmac.md) — HMAC pour les requêtes canoniques façon AWS,
  JWT pour un bearer sans état).
- **Tokens SSO** que vous remettez à un tiers.

Si vous voulez une API clé en main **login → access + refresh → refresh →
logout** avec révocation de tokens, ne la construisez pas là-dessus — utilisez
l'[API d'authentification JWT](auth-jwt-api.md), qui enveloppe ce module avec
rotation + un magasin de révocation. Et si vous devez déconnecter un utilisateur
de force *maintenant*, préférez une [Session](auth-sessions.md) révocable : un
JWT simple reste valide jusqu'à son expiration.

---

## Construire des claims

`Claims` enveloppe un objet JSON, de sorte que les claims standard et vos propres
champs d'extension coexistent :

```rust
let mut claims = Claims::new("user-42")     // définit `sub` + `iat=now`
    .ttl(Duration::from_secs(3600))         // définit `iat`=now et `exp`=now+ttl
    .issuer("api.example.com")              // `iss`
    .audience("web-client")                 // `aud`
    .jti("unique-token-id");                // `jti` (pour votre propre liste de blocage)
claims.set("role", "admin");                // toute valeur Serialize
claims.set("org_id", 7_i64);
```

| Builder / setter | Claim |
|---|---|
| `Claims::new(sub)` | `sub` + `iat` |
| `Claims::empty()` | aucune (contrôle total) |
| `.ttl(Duration)` | `iat` (now) + `exp` (now+ttl) |
| `.expires_at(secs)` / `.not_before(secs)` | `exp` / `nbf` absolus |
| `.issuer(s)` / `.audience(s)` / `.jti(s)` | `iss` / `aud` / `jti` |
| `.set(name, value)` | tout claim personnalisé |

Relisez-les avec `.subject()` et `.get::<T>(name)` (renvoie `None` pour un claim
absent ou du mauvais type).

### Votre propre struct de claims

Un *claim* est une valeur nommée dans le token. Si votre token porte toujours
les mêmes claims, décrivez-les une fois dans une struct. `encode_claims` signe
la struct, et `decode_claims` vous la rend :

```rust
use rustango::auth::jwt::{decode_claims, encode_claims, Validation};

#[derive(serde::Serialize, serde::Deserialize)]
struct Access {
    sub: String,
    exp: u64,       // la seconde où le token se termine, en heure Unix
    role: String,
}

let mine = Access { sub: "user-42".into(), exp: 4_000_000_000, role: "admin".into() };
let token = encode_claims(&mine, secret)?;
let back: Access = decode_claims(&token, secret, &Validation::new())?;
```

- Tous les contrôles passent avant que votre struct soit remplie. Un claim que
  votre struct ne nomme pas est contrôlé quand même.
- Une struct qui ne correspond pas au token donne `JwtError::Decode`.
- `exp`, `nbf` et `iat` doivent être des nombres, sinon `encode_claims` refuse
  de signer. Pour un champ `Option`, ajoutez
  `#[serde(skip_serializing_if = "Option::is_none")]`.
- Pour une paire de clés ou un JWKS, passez par les deux étapes :
  `Claims::from_typed(&mine)?` avant `encode_with_key`, et
  `.to_typed::<Access>()?` sur ce que le vérificateur a renvoyé.

---

## Vérifier un token

```rust
use rustango::auth::jwt::{decode, JwtError};

match decode(&token, secret) {
    Ok(claims) => { /* faire confiance à claims.subject() etc. */ }
    Err(JwtError::Expired(_))      => { /* 401 — token périmé */ }
    Err(JwtError::BadSignature)    => { /* 401 — falsifié ou mauvaise clé */ }
    Err(JwtError::NotYetValid(_))  => { /* nbf dans le futur */ }
    Err(_)                         => { /* malformé / alg non supporté */ }
}
```

`decode` vérifie la **signature**, puis l'en-tête `alg`, puis `exp` et `nbf`.
**`exp` est obligatoire** : un token sans `exp` échoue avec
`JwtError::MissingExp`, car il n'expirerait jamais. Pour un token de service
qui n'expire pas à dessein, appelez `decode_allowing_no_exp(token, secret)` (ou
`decode_at_allowing_no_exp` avec une heure fixée) ; tous les autres contrôles
s'exécutent quand même.

Pour tester le
comportement de la fenêtre temporelle (ou ajouter une tolérance de dérive),
`decode_at(token, secret, now)` vous permet de fixer la seconde « courante » :

```rust
let token = encode(&Claims::new("x").expires_at(1000), secret)?;
assert!(decode_at(&token, secret, 500).is_ok());                     // avant exp
assert!(matches!(decode_at(&token, secret, 2000), Err(JwtError::Expired(_)))); // après
```

### Lire un token expiré

Parfois, vous voulez savoir à qui était un vieux token : lors d'une
déconnexion, ou sur une page « votre lien a expiré, en envoyer un autre ».
`allow_expired()` accepte un token dont l'`exp` est passé :

```rust
use rustango::auth::jwt::{decode_with, Validation};

let check = Validation::new().allow_expired();   // désactivé tant que vous ne l'appelez pas
let old = decode_with(&token, secret, &check)?;
let who = old.subject();
```

La signature, l'algorithme, `nbf`, `iss` et `aud` restent contrôlés, et un
token sans `exp` reste refusé. **Ne connectez jamais personne avec un tel
token.** C'est comme un passeport périmé : il dit qui est la personne, mais il
n'ouvre aucune frontière.

---

## Modèle de sécurité

C'est du code de frontière d'authentification — trois choses à savoir
impérativement :

1. **`decode` ne valide PAS `iss` / `aud`.** Une signature valide prouve que le
   token a été forgé avec votre secret, pas qu'il a été forgé *pour votre
   service*. Si vous définissez `iss`/`aud` à l'émission, vérifiez avec
   `decode_with` et une `Validation`. Un écart donne
   `JwtError::InvalidIssuer` / `InvalidAudience` :

   ```rust
   use rustango::auth::jwt::{decode_with, Validation};

   let check = Validation::new()
       .issuer("api.example.com")
       .audience("web-client")             // répéter pour en accepter plusieurs
       .leeway(Duration::from_secs(30));   // dérive d'horloge sur exp / nbf
   let c = decode_with(&token, secret, &check)?;
   ```

2. **Le secret doit faire ≥ 32 octets** — `encode` refuse de signer avec une clé
   plus courte et renvoie `JwtError::WeakKey`, et `decode` fait de même (une clé courte est devinable, et une clé HMAC devinable signifie
   des tokens falsifiables). HS256 est symétrique : quiconque possède le secret
   de vérification peut aussi *forger* des tokens, il reste donc à l'intérieur de
   votre frontière de confiance (service unique / backend partagé). L'émission de
   tokens inter-organisations demande du RS256/ES256 asymétrique : voir
   [Clés publiques et JWKS](#clés-publiques-et-jwks).

3. **`alg=none` et la falsification sont rejetés.** `decode` fige HS256 (la
   falsification classique « alg: none » est refusée), et toute modification de
   l'en-tête ou du payload casse la signature — vérifiée par une comparaison à
   temps constant.

`decode` n'accorde **aucune tolérance de dérive d'horloge** : `exp`/`nbf` se
comparent à la seconde courante exacte. Si les horloges de l'émetteur et du
vérificateur dérivent, définissez `Validation::leeway`.

---

## Clés publiques et JWKS

Avec la fonctionnalité `jwt-asym`, une clé privée signe et une clé publique
vérifie (RS256, ES256 ou EdDSA avec Ed25519). Un service qui ne fait que vérifier détient la clé
publique et ne peut donc pas émettre de tokens. Avec `jwt-jwks`, `Jwks` vérifie
les tokens d'un fournisseur d'identité contre l'URL de son jeu de clés.

```rust
use rustango::auth::jwt::{decode_with_key, encode_with_key, PrivateKey, PublicKey, Validation};

// Émetteur : un PEM PKCS#8 `PRIVATE KEY` (ou PKCS#1 `RSA PRIVATE KEY`).
let signing = PrivateKey::from_pem(&private_pem)?.kid("2026-12");
let token = encode_with_key(&claims, &signing)?;

// Vérificateur : un PEM `PUBLIC KEY`. Une clé RSA vérifie RS256, une clé P-256 ES256,
// une clé Ed25519 EdDSA.
let key = PublicKey::from_pem(&public_pem)?;
let check = Validation::new().issuer("auth.example.com").audience("api");
let verified = decode_with_key(&token, &key, &check)?;
```

```rust
use rustango::auth::jwt::{Algorithm, Jwks, Validation};

// Le jeu de clés est mis en cache pour tout le processus, par URL.
let jwks = Jwks::new("https://idp.example.com/.well-known/jwks.json")
    .algorithms([Algorithm::Rs256]);   // facultatif : RS256, ES256 et EdDSA par défaut
let check = Validation::new()
    .issuer("https://idp.example.com/")
    .audience("my-api")
    .leeway(Duration::from_secs(30));
let claims = jwks.decode(&token, &check).await?;
```

La clé choisit toujours l'algorithme : un token dont l'`alg` n'est pas celui de
sa clé est refusé. Dans un key set, une clé Ed25519 est une clé `OKP` avec
`crv: Ed25519`.

- **Épinglage de l'algorithme.** Un vérificateur n'accepte que ses propres
  algorithmes : une clé publique le sien, `Jwks` ceux que vous listez. Tout
  autre en-tête `alg`, `none` et HS256 compris, donne
  `JwtError::UnsupportedAlg`. Une clé publique n'est jamais utilisée comme
  secret HMAC.
- **Rotation des clés.** Le jeu est mis en cache pour son
  `Cache-Control: max-age` (5 minutes à 1 jour, 1 heure sans en-tête). Un token
  avec un `kid` inconnu recharge le jeu au plus une fois par minute ; d'ici là
  il échoue avec `JwtError::UnknownKey`.
- **Réseau.** La récupération refuse les hôtes privés et de bouclage ; listez
  un fournisseur d'identité interne dans `RUSTANGO_OUTBOUND_ALLOW`. Une
  récupération échouée donne `JwtError::Key`.
- **Clés.** Les clés RSA doivent faire au moins 2048 bits. Convertissez d'abord
  une `EC PRIVATE KEY` SEC1 : `openssl pkcs8 -topk8 -nocrypt -in ec.pem`.

---

## Inspecter sans vérifier

`decode_unverified` lit le payload **sans** vérifier la signature ni
l'expiration — utile uniquement pour jeter un œil à un claim (p. ex. un id de
clé) afin de choisir le bon secret, puis d'appeler `decode` pour de vrai.

```rust
let peek = rustango::auth::jwt::decode_unverified(&token)?;   // PAS de confiance
let kid = peek.get::<String>("key_id");   // votre propre claim, posé à l'émission
// ... rechercher le secret pour `key_id`, puis vérifier correctement :
let claims = decode(&token, &resolved_secret)?;
```

Elle ne lit que les claims du payload. L'en-tête JOSE, donc un `kid` d'en-tête,
n'est pas renvoyé : mettez votre propre claim d'id de clé dans le jeton si vous
faites tourner les secrets.

**N'autorisez jamais sur la sortie de `decode_unverified`** — elle ne porte
aucune garantie d'intégrité.

---

## Notes et limites

- **HS256 par défaut** — `encode` / `decode` utilisent un seul secret partagé.
  RS256, ES256, EdDSA et JWKS sont optionnels (`jwt-asym`, `jwt-jwks`) : ils ajoutent
  `ring`, et `jwt-jwks` un client HTTP.
- **Sans état = non révocable.** Un JWT simple est valide jusqu'à `exp`. Si vous
  avez besoin de « déconnexion immédiate » / de révocation par token, utilisez
  l'[API d'authentification JWT](auth-jwt-api.md) (liste de blocage JTI) ou une
  [Session](auth-sessions.md) (supprimez l'entrée côté serveur).
- **Gardez `exp` court** pour les access tokens (quelques minutes). Les JWT
  simples à longue durée de vie sont un risque précisément parce qu'ils ne
  peuvent pas être révoqués.
- Associez l'émission aux [Mots de passe](auth-passwords.md) (vérifier, puis
  émettre) et protégez les routes d'API via le `JwtBackend` de la [chaîne de
  backends d'authentification](auth-backends.md).


---

## Voir aussi

- [API d'authentification JWT](auth-jwt-api.md)
- [Backends d'authentification](auth-backends.md)
- [Clés d'API](auth-api-keys.md)
- [Sessions](auth-sessions.md)
