# JWT (eigenständig)

Ein JSON Web Token ist ein **zustandsloses** Credential: eine signierte,
in sich geschlossene Zeichenkette, die der Client bei jeder Anfrage sendet und
die Ihr Server mit einem Secret verifiziert — ohne Datenbank- oder
Cache-Abfrage pro Anfrage. Das Modul `rustango::auth::jwt` von **Rustango** ist der
minimale Baustein: `encode` zum Signieren von Claims, `decode` zum Verifizieren
und Zurücklesen, HS256 unter der Haube.

[![Eigenständiges JWT in Rustango: Claims tragen sub-/exp-/benutzerdefinierte Felder, encode() signiert mit einem gemeinsamen Secret, decode() verifiziert Signatur + Ablauf](../img/auth-jwt.png)](../img/auth-jwt.png)

> **Quelle:** `rustango::auth::jwt` (`Claims`, `encode`, `decode`, `decode_at`,
> `decode_with`, `Validation`, `decode_allowing_no_exp`, `decode_unverified`,
> `encode_claims`, `decode_claims`, `JwtError`) — hinter dem Feature `jwt` (in `batteries`,
> nicht im Standardsatz). Für eine schlüsselfertige Access+Refresh-**API** mit Widerruf siehe
> [JWT-Auth-API](auth-jwt-api.md).
> RS256 / ES256 / EdDSA (`PublicKey`, `PrivateKey`, `encode_with_key`, `decode_with_key`) liegen
> hinter `jwt-asym`, `Jwks` hinter `jwt-jwks`; beide sind nicht in `batteries`.
>
> **Lauffähige Version:** Die Snippets sind aus dem getesteten
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_jwt.rs) kopiert —
> `cargo test -p auth_demo --test auth_jwt`. Die Schlüsselpaar-Snippets:
> `cargo test -p rustango --features jwt-jwks --test auth_jwt_asym_doc`.

> **Ein Begriff hier neu für Sie?** *JWT*, *Claims*, *zustandslos*, *Secret* —
> siehe das [Glossar](glossary.md).

> Vertiefende Ergänzung zum Abschnitt „JWTs ausstellen und erneuern“ des
> [Sicherheitsleitfadens](security.md).

---

## Inhaltsverzeichnis
- [Schnellstart](#schnellstart) · [Wann einsetzen](#wann-ein-eigenständiges-jwt-einsetzen)
- [Claims erstellen](#claims-erstellen) · [Verifizieren](#einen-token-verifizieren)
- [Sicherheitsmodell](#sicherheitsmodell) — unbedingt lesen · [Öffentliche Schlüssel und JWKS](#öffentliche-schlüssel-und-jwks)
- [Inspizieren ohne Vertrauen](#inspizieren-ohne-verifizieren)
- [Hinweise und Grenzen](#hinweise-und-grenzen)

---

## Schnellstart

```rust
use rustango::auth::jwt::{Claims, encode, decode};
use std::time::Duration;

// HS256 ist symmetrisch — dasselbe Secret signiert und verifiziert. Muss >= 32 Bytes sein.
let secret = b"a-shared-signing-secret-at-least-32-bytes!!";

let mut claims = Claims::new("user-42").ttl(Duration::from_secs(900));
claims.set("roles", vec!["editor", "author"]);

let token = encode(&claims, secret)?;        // header.payload.signature

let verified = decode(&token, secret)?;       // prüft Signatur + exp/nbf
assert_eq!(verified.subject(), Some("user-42"));
let roles: Vec<String> = verified.get("roles").unwrap();
```

---

## Wann ein eigenständiges JWT einsetzen

Greifen Sie zu `rustango::auth::jwt`, wenn Sie einen schlichten signierten Token wollen
und den Lebenszyklus selbst verwalten:

- **Magic-Link- / Einmal-Tokens** — wenige Claims (Benutzer-ID, Zweck, kurzes
  `exp`).
  Siehe [Magic Links & Auth-Abläufe](auth-flows.md).
- **Service-zu-Service**-Bearer-Tokens (das JWT-Gegenstück zur [HMAC-
  Anfragesignierung](auth-hmac.md) — HMAC für kanonische Anfragen im AWS-Stil,
  JWT für einen zustandslosen Bearer).
- **SSO-Tokens**, die Sie an einen Dritten übergeben.

Wenn Sie eine schlüsselfertige **login → access + refresh → refresh →
logout**-API mit Token-Widerruf wollen, bauen Sie sie nicht darauf auf —
verwenden Sie die [JWT-Auth-API](auth-jwt-api.md), die dieses Modul mit Rotation +
einem Widerrufsspeicher umhüllt. Und wenn Sie einen Benutzer *jetzt* zwangsweise
abmelden müssen, bevorzugen Sie eine widerrufbare [Session](auth-sessions.md):
Ein einfaches JWT ist gültig, bis es abläuft.

---

## Claims erstellen

`Claims` umhüllt ein JSON-Objekt, sodass Standard-Claims und Ihre eigenen
Erweiterungsfelder koexistieren:

```rust
let mut claims = Claims::new("user-42")     // setzt `sub` + `iat=now`
    .ttl(Duration::from_secs(3600))         // setzt `iat`=now und `exp`=now+ttl
    .issuer("api.example.com")              // `iss`
    .audience("web-client")                 // `aud`
    .jti("unique-token-id");                // `jti` (für Ihre eigene Sperrliste)
claims.set("role", "admin");                // beliebiger Serialize-Wert
claims.set("org_id", 7_i64);
```

| Builder / Setter | Claim |
|---|---|
| `Claims::new(sub)` | `sub` + `iat` |
| `Claims::empty()` | keine (volle Kontrolle) |
| `.ttl(Duration)` | `iat` (now) + `exp` (now+ttl) |
| `.expires_at(secs)` / `.not_before(secs)` | absolutes `exp` / `nbf` |
| `.issuer(s)` / `.audience(s)` / `.jti(s)` | `iss` / `aud` / `jti` |
| `.set(name, value)` | beliebiger benutzerdefinierter Claim |

Lesen Sie sie mit `.subject()` und `.get::<T>(name)` zurück (liefert `None` für
einen fehlenden oder falsch typisierten Claim).

### Ihr eigenes Claims-Struct

Ein *Claim* ist ein benannter Wert im Token. Trägt Ihr Token immer dieselben
Claims, beschreiben Sie sie einmal als Struct. `encode_claims` signiert das
Struct, und `decode_claims` gibt es zurück:

```rust
use rustango::auth::jwt::{decode_claims, encode_claims, Validation};

#[derive(serde::Serialize, serde::Deserialize)]
struct Access {
    sub: String,
    exp: u64,       // die Sekunde, in der der Token endet, als Unix-Zeit
    role: String,
}

let mine = Access { sub: "user-42".into(), exp: 4_000_000_000, role: "admin".into() };
let token = encode_claims(&mine, secret)?;
let back: Access = decode_claims(&token, secret, &Validation::new())?;
```

- Alle Prüfungen laufen, bevor Ihr Struct gefüllt wird. Ein Claim, den Ihr
  Struct nicht nennt, wird trotzdem geprüft.
- Passt das Struct nicht zum Token, ist das `JwtError::Decode`.
- `exp`, `nbf` und `iat` müssen Zahlen sein, sonst signiert `encode_claims`
  nicht. Bei einem `Option`-Feld ergänzen Sie
  `#[serde(skip_serializing_if = "Option::is_none")]`.
- Für ein Schlüsselpaar oder ein JWKS nehmen Sie die zwei Schritte:
  `Claims::from_typed(&mine)?` vor `encode_with_key`, und
  `.to_typed::<Access>()?` auf dem Ergebnis des Verifizierers.

---

## Einen Token verifizieren

```rust
use rustango::auth::jwt::{decode, JwtError};

match decode(&token, secret) {
    Ok(claims) => { /* claims.subject() usw. vertrauen */ }
    Err(JwtError::Expired(_))      => { /* 401 — Token abgelaufen */ }
    Err(JwtError::BadSignature)    => { /* 401 — gefälscht oder falscher Schlüssel */ }
    Err(JwtError::NotYetValid(_))  => { /* nbf in der Zukunft */ }
    Err(_)                         => { /* fehlerhaft / nicht unterstützter alg */ }
}
```

`decode` verifiziert die **Signatur**, dann den `alg`-Header, dann `exp` und
`nbf`. **`exp` ist Pflicht**: Ein Token ohne `exp` scheitert mit
`JwtError::MissingExp`, weil er nie abliefe. Für einen bewusst nicht
ablaufenden Service-Token rufen Sie `decode_allowing_no_exp(token, secret)` auf
(oder `decode_at_allowing_no_exp` mit fester Zeit); alle anderen Prüfungen
laufen weiter.

Um das Verhalten des
Zeitfensters zu testen (oder eine Skew-Toleranz hinzuzufügen), lässt
`decode_at(token, secret, now)` Sie die „aktuelle“ Sekunde festlegen:

```rust
let token = encode(&Claims::new("x").expires_at(1000), secret)?;
assert!(decode_at(&token, secret, 500).is_ok());                     // vor exp
assert!(matches!(decode_at(&token, secret, 2000), Err(JwtError::Expired(_)))); // danach
```

### Einen abgelaufenen Token lesen

Manchmal wollen Sie wissen, für wen ein alter Token war: bei einem Logout oder
auf einer Seite „Ihr Link ist abgelaufen, neuen senden“. `allow_expired()`
akzeptiert einen Token, dessen `exp` vorbei ist:

```rust
use rustango::auth::jwt::{decode_with, Validation};

let check = Validation::new().allow_expired();   // aus, solange Sie es nicht aufrufen
let old = decode_with(&token, secret, &check)?;
let who = old.subject();
```

Signatur, Algorithmus, `nbf`, `iss` und `aud` werden weiter geprüft, und ein
Token ohne `exp` wird weiter abgelehnt. **Melden Sie mit so einem Token nie
jemanden an.** Er ist wie ein abgelaufener Reisepass: Er sagt, wer die Person
ist, öffnet aber keine Grenze.

---

## Sicherheitsmodell

Dies ist Code an der Auth-Grenze — drei Dinge, die Sie wissen müssen:

1. **`decode` validiert `iss` / `aud` NICHT.** Eine gültige Signatur beweist,
   dass der Token mit Ihrem Secret erzeugt wurde, nicht dass er *für Ihren
   Dienst* erzeugt wurde. Wenn Sie `iss`/`aud` bei der Ausstellung setzen,
   verifizieren Sie mit `decode_with` und einer `Validation`. Eine Abweichung
   ist `JwtError::InvalidIssuer` / `InvalidAudience`:

   ```rust
   use rustango::auth::jwt::{decode_with, Validation};

   let check = Validation::new()
       .issuer("api.example.com")
       .audience("web-client")             // wiederholen, um mehrere zu akzeptieren
       .leeway(Duration::from_secs(30));   // Uhren-Skew bei exp / nbf
   let c = decode_with(&token, secret, &check)?;
   ```

2. **Das Secret muss ≥ 32 Bytes sein** — `encode` weigert sich, mit einem
   kürzeren Schlüssel zu signieren, und liefert `JwtError::WeakKey`, und `decode` tut dasselbe (ein kurzer Schlüssel ist erratbar, und ein
   erratbarer HMAC-Schlüssel bedeutet fälschbare Tokens). HS256 ist symmetrisch:
   Wer das Verifizierungs-Secret besitzt, kann auch Tokens *erzeugen*, es bleibt
   also innerhalb Ihrer Vertrauensgrenze (einzelner Dienst / gemeinsames
   Backend). Die organisationsübergreifende Token-Ausstellung verlangt
   asymmetrisches RS256/ES256: siehe
   [Öffentliche Schlüssel und JWKS](#öffentliche-schlüssel-und-jwks).

3. **`alg=none` und Manipulation werden abgelehnt.** `decode` fixiert HS256 (die
   klassische „alg: none“-Fälschung wird verweigert), und jede Änderung an
   Header oder Payload bricht die Signatur — verifiziert durch einen Vergleich
   in konstanter Zeit.

`decode` erlaubt **keinen Spielraum für Uhren-Skew**: `exp`/`nbf` vergleichen mit
der exakten aktuellen Sekunde. Wenn die Uhren von Aussteller und Verifizierer
auseinanderdriften, setzen Sie `Validation::leeway`.

---

## Öffentliche Schlüssel und JWKS

Mit dem Feature `jwt-asym` signiert ein privater Schlüssel und ein öffentlicher
verifiziert (RS256, ES256 oder EdDSA mit Ed25519). Ein Dienst, der nur verifiziert, hält den
öffentlichen Schlüssel und kann daher keine Tokens erzeugen. Mit `jwt-jwks`
verifiziert `Jwks` Tokens eines Identity Providers gegen dessen Key-Set-URL.

```rust
use rustango::auth::jwt::{decode_with_key, encode_with_key, PrivateKey, PublicKey, Validation};

// Aussteller: ein PEM als PKCS#8 `PRIVATE KEY` (oder PKCS#1 `RSA PRIVATE KEY`).
let signing = PrivateKey::from_pem(&private_pem)?.kid("2026-12");
let token = encode_with_key(&claims, &signing)?;

// Verifizierer: ein PEM `PUBLIC KEY`. Ein RSA-Schlüssel prüft RS256, ein P-256-Schlüssel ES256,
// ein Ed25519-Schlüssel EdDSA.
let key = PublicKey::from_pem(&public_pem)?;
let check = Validation::new().issuer("auth.example.com").audience("api");
let verified = decode_with_key(&token, &key, &check)?;
```

```rust
use rustango::auth::jwt::{Algorithm, Jwks, Validation};

// Das Key-Set wird prozessweit pro URL gecacht.
let jwks = Jwks::new("https://idp.example.com/.well-known/jwks.json")
    .algorithms([Algorithm::Rs256]);   // optional: standardmäßig RS256, ES256 und EdDSA
let check = Validation::new()
    .issuer("https://idp.example.com/")
    .audience("my-api")
    .leeway(Duration::from_secs(30));
let claims = jwks.decode(&token, &check).await?;
```

Der Schlüssel bestimmt immer den Algorithmus: ein Token, dessen `alg` nicht
der seines Schlüssels ist, wird abgelehnt. In einem Key-Set ist ein
Ed25519-Schlüssel ein `OKP`-Schlüssel mit `crv: Ed25519`.

- **Algorithmus-Pinning.** Ein Verifizierer akzeptiert nur seine eigenen
  Algorithmen: ein öffentlicher Schlüssel seinen einen, `Jwks` die angegebenen.
  Jeder andere `alg`-Header, auch `none` und HS256, ist
  `JwtError::UnsupportedAlg`. Ein öffentlicher Schlüssel wird nie als
  HMAC-Secret verwendet.
- **Schlüsselrotation.** Das Set wird für sein `Cache-Control: max-age` gecacht
  (5 Minuten bis 1 Tag, ohne Angabe 1 Stunde). Ein Token mit unbekannter `kid`
  lädt das Set höchstens einmal pro Minute neu; bis dahin scheitert es mit
  `JwtError::UnknownKey`.
- **Netzwerk.** Der Abruf verweigert private und Loopback-Hosts; tragen Sie
  einen internen Identity Provider in `RUSTANGO_OUTBOUND_ALLOW` ein. Ein
  fehlgeschlagener Abruf ist `JwtError::Key`.
- **Schlüssel.** RSA-Schlüssel brauchen mindestens 2048 Bit. Wandeln Sie einen
  SEC1-`EC PRIVATE KEY` zuerst um: `openssl pkcs8 -topk8 -nocrypt -in ec.pem`.

---

## Inspizieren ohne Verifizieren

`decode_unverified` liest das Payload, **ohne** Signatur oder Ablauf zu prüfen —
nützlich nur, um einen Blick auf einen Claim zu werfen (z. B. eine Schlüssel-ID),
damit Sie das richtige Secret wählen können, und rufen Sie dann `decode` echt auf.

```rust
let peek = rustango::auth::jwt::decode_unverified(&token)?;   // NICHT vertrauenswürdig
let kid = peek.get::<String>("key_id");   // Ihr eigener Claim, beim Ausstellen gesetzt
// ... das Secret für `key_id` nachschlagen, dann korrekt verifizieren:
let claims = decode(&token, &resolved_secret)?;
```

Es liest nur Payload-Claims. Der JOSE-Header und damit ein `kid` im Header
werden nicht zurückgegeben: Legen Sie einen eigenen Schlüssel-ID-Claim ins
Token, wenn Sie Secrets rotieren.

**Autorisieren Sie niemals auf Basis der Ausgabe von `decode_unverified`** — sie
trägt keine Integritätsgarantie.

---

## Hinweise und Grenzen

- **Standardmäßig HS256** — `encode` / `decode` nutzen ein gemeinsames Secret.
  RS256, ES256, EdDSA und JWKS sind optional (`jwt-asym`, `jwt-jwks`): sie bringen
  `ring` mit, `jwt-jwks` zusätzlich einen HTTP-Client.
- **Zustandslos = nicht widerrufbar.** Ein einfaches JWT ist gültig bis `exp`.
  Wenn Sie „jetzt abmelden“ / Widerruf pro Token benötigen, verwenden Sie die
  [JWT-Auth-API](auth-jwt-api.md) (JTI-Sperrliste) oder eine
  [Session](auth-sessions.md) (löschen Sie den Servereintrag).
- **Halten Sie `exp` kurz** für Access-Tokens (Minuten). Langlebige einfache
  JWTs sind gerade deshalb ein Risiko, weil sie nicht widerrufen werden können.
- Verbinden Sie die Ausstellung mit [Passwörtern](auth-passwords.md)
  (verifizieren, dann ausstellen) und schützen Sie API-Routen über das
  `JwtBackend` der [Auth-Backend-Kette](auth-backends.md).


---

## Siehe auch

- [JWT-Auth-API](auth-jwt-api.md)
- [Auth-Backends](auth-backends.md)
- [API-Schlüssel](auth-api-keys.md)
- [Sessions](auth-sessions.md)
