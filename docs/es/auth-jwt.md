# JWT (independiente)

Un JSON Web Token es una credencial **sin estado**: una cadena firmada y
autónoma que el cliente envía en cada petición, y que tu servidor verifica con
un secreto — sin consultas a base de datos ni a caché por petición. El módulo
`rustango::auth::jwt` de **Rustango** es el bloque mínimo: `encode` para firmar
claims, `decode` para verificarlos y volver a leerlos, HS256 por debajo.

[![JWT independiente en Rustango: los Claims llevan campos sub/exp/personalizados, encode() firma con un secreto compartido, decode() verifica la firma + la expiración](../img/auth-jwt.png)](../img/auth-jwt.png)

> **Fuente:** `rustango::auth::jwt` (`Claims`, `encode`, `decode`, `decode_at`,
> `decode_with`, `Validation`, `decode_allowing_no_exp`, `decode_unverified`,
> `encode_claims`, `decode_claims`, `JwtError`) — tras la característica `jwt` (en `batteries`,
> no en el conjunto por defecto). Para una **API** access+refresh lista para usar con revocación, consulta
> [API de autenticación JWT](auth-jwt-api.md).
> RS256 / ES256 / EdDSA (`PublicKey`, `PrivateKey`, `encode_with_key`, `decode_with_key`) están
> tras `jwt-asym`, y `Jwks` tras `jwt-jwks`; ninguno está en `batteries`.
>
> **Versión ejecutable:** los fragmentos están copiados del test
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_jwt.rs) —
> `cargo test -p auth_demo --test auth_jwt`. Los fragmentos con par de claves:
> `cargo test -p rustango --features jwt-jwks --test auth_jwt_asym_doc`.

> **¿Algún término te resulta nuevo?** *JWT*, *claims*, *sin estado*, *secreto* — consulta el
> [glosario](glossary.md).

> Complemento en profundidad de la sección «Emitir y renovar JWT» de la
> [Guía de seguridad](security.md).

---

## Tabla de contenidos
- [Inicio rápido](#inicio-rápido) · [Cuándo usarlo](#cuándo-usar-un-jwt-independiente)
- [Construir claims](#construir-claims) · [Verificar](#verificar-un-token)
- [Modelo de seguridad](#modelo-de-seguridad) — léelo · [Claves públicas y JWKS](#claves-públicas-y-jwks)
- [Inspeccionar sin confiar](#inspeccionar-sin-verificar)
- [Notas y límites](#notas-y-límites)

---

## Inicio rápido

```rust
use rustango::auth::jwt::{Claims, encode, decode};
use std::time::Duration;

// HS256 es simétrico — el mismo secreto firma y verifica. Debe tener >= 32 bytes.
let secret = b"a-shared-signing-secret-at-least-32-bytes!!";

let mut claims = Claims::new("user-42").ttl(Duration::from_secs(900));
claims.set("roles", vec!["editor", "author"]);

let token = encode(&claims, secret)?;        // header.payload.signature

let verified = decode(&token, secret)?;       // comprueba la firma + exp/nbf
assert_eq!(verified.subject(), Some("user-42"));
let roles: Vec<String> = verified.get("roles").unwrap();
```

---

## Cuándo usar un JWT independiente

Recurre a `rustango::auth::jwt` cuando quieras un simple token firmado y vayas a
gestionar el ciclo de vida tú mismo:

- **Enlaces mágicos / tokens de un solo uso** — unos pocos claims (id de
  usuario, propósito, `exp` corto).
  Consulta [Enlaces mágicos y flujos de autenticación](auth-flows.md).
- **Tokens bearer de servicio a servicio** (el hermano JWT de la [firma de
  peticiones HMAC](auth-hmac.md) — HMAC para peticiones canónicas al estilo AWS,
  JWT para un bearer sin estado).
- **Tokens SSO** que entregas a un tercero.

Si quieres una API llave en mano **login → access + refresh → refresh →
logout** con revocación de tokens, no la construyas sobre esto — usa la
[API de autenticación JWT](auth-jwt-api.md), que envuelve este módulo con
rotación + un almacén de revocación. Y si necesitas cerrar la sesión de un
usuario a la fuerza *ahora mismo*, prefiere una [Sesión](auth-sessions.md)
revocable: un JWT simple es válido hasta que expire.

---

## Construir claims

`Claims` envuelve un objeto JSON, de modo que los claims estándar y tus propios
campos de extensión coexisten:

```rust
let mut claims = Claims::new("user-42")     // establece `sub` + `iat=now`
    .ttl(Duration::from_secs(3600))         // establece `iat`=now y `exp`=now+ttl
    .issuer("api.example.com")              // `iss`
    .audience("web-client")                 // `aud`
    .jti("unique-token-id");                // `jti` (para tu propia lista de bloqueo)
claims.set("role", "admin");                // cualquier valor Serialize
claims.set("org_id", 7_i64);
```

| Builder / setter | Claim |
|---|---|
| `Claims::new(sub)` | `sub` + `iat` |
| `Claims::empty()` | ninguno (control total) |
| `.ttl(Duration)` | `iat` (now) + `exp` (now+ttl) |
| `.expires_at(secs)` / `.not_before(secs)` | `exp` / `nbf` absolutos |
| `.issuer(s)` / `.audience(s)` / `.jti(s)` | `iss` / `aud` / `jti` |
| `.set(name, value)` | cualquier claim personalizado |

Léelos de vuelta con `.subject()` y `.get::<T>(name)` (devuelve `None` para un
claim ausente o con tipo incorrecto).

### Tu propio struct de claims

Un *claim* es un valor con nombre dentro del token. Si tu token lleva siempre
los mismos claims, descríbelos una vez como un struct. `encode_claims` firma el
struct y `decode_claims` te lo devuelve:

```rust
use rustango::auth::jwt::{decode_claims, encode_claims, Validation};

#[derive(serde::Serialize, serde::Deserialize)]
struct Access {
    sub: String,
    exp: u64,       // el segundo en que termina el token, en hora Unix
    role: String,
}

let mine = Access { sub: "user-42".into(), exp: 4_000_000_000, role: "admin".into() };
let token = encode_claims(&mine, secret)?;
let back: Access = decode_claims(&token, secret, &Validation::new())?;
```

- Todas las comprobaciones se ejecutan antes de rellenar tu struct. Un claim
  que tu struct no nombra también se comprueba.
- Un struct que no encaja con el token es `JwtError::Decode`.
- `exp`, `nbf` e `iat` deben ser números, o `encode_claims` se niega a firmar.
  En un campo `Option`, añade `#[serde(skip_serializing_if = "Option::is_none")]`.
- Para un par de claves o un JWKS, usa los dos pasos:
  `Claims::from_typed(&mine)?` antes de `encode_with_key`, y
  `.to_typed::<Access>()?` sobre lo que devolvió el verificador.

---

## Verificar un token

```rust
use rustango::auth::jwt::{decode, JwtError};

match decode(&token, secret) {
    Ok(claims) => { /* confiar en claims.subject() etc. */ }
    Err(JwtError::Expired(_))      => { /* 401 — token caducado */ }
    Err(JwtError::BadSignature)    => { /* 401 — falsificado o clave incorrecta */ }
    Err(JwtError::NotYetValid(_))  => { /* nbf en el futuro */ }
    Err(_)                         => { /* malformado / alg no soportado */ }
}
```

`decode` verifica la **firma**, luego la cabecera `alg`, luego `exp` y `nbf`.
**`exp` es obligatorio**: un token sin `exp` falla con `JwtError::MissingExp`,
porque nunca caducaría. Para un token de servicio que no caduca a propósito,
llama a `decode_allowing_no_exp(token, secret)` (o a
`decode_at_allowing_no_exp` con una hora fija); el resto de comprobaciones se
siguen ejecutando.

Para probar el
comportamiento de la ventana temporal (o añadir tolerancia de desfase),
`decode_at(token, secret, now)` te permite fijar el segundo «actual»:

```rust
let token = encode(&Claims::new("x").expires_at(1000), secret)?;
assert!(decode_at(&token, secret, 500).is_ok());                     // antes de exp
assert!(matches!(decode_at(&token, secret, 2000), Err(JwtError::Expired(_)))); // después
```

### Leer un token caducado

A veces quieres saber de quién era un token viejo: en un cierre de sesión, o en
una página «tu enlace ha caducado, envía otro». `allow_expired()` acepta un
token cuyo `exp` ya pasó:

```rust
use rustango::auth::jwt::{decode_with, Validation};

let check = Validation::new().allow_expired();   // desactivado si no lo llamas
let old = decode_with(&token, secret, &check)?;
let who = old.subject();
```

La firma, el algoritmo, `nbf`, `iss` y `aud` se siguen comprobando, y un token
sin `exp` se sigue rechazando. **Nunca inicies la sesión de nadie con un token
así.** Es como un pasaporte caducado: dice quién es la persona, pero no abre
ninguna frontera.

---

## Modelo de seguridad

Esto es código de frontera de autenticación — tres cosas que debes saber
obligatoriamente:

1. **`decode` NO valida `iss` / `aud`.** Una firma válida prueba que el token se
   acuñó con tu secreto, no que se acuñó *para tu servicio*. Si estableces
   `iss`/`aud` en el momento de la emisión, verifica con `decode_with` y una
   `Validation`. Una discrepancia es `JwtError::InvalidIssuer` / `InvalidAudience`:

   ```rust
   use rustango::auth::jwt::{decode_with, Validation};

   let check = Validation::new()
       .issuer("api.example.com")
       .audience("web-client")             // repite para aceptar varias
       .leeway(Duration::from_secs(30));   // desfase de reloj en exp / nbf
   let c = decode_with(&token, secret, &check)?;
   ```

2. **El secreto debe tener ≥ 32 bytes** — `encode` se niega a firmar con una
   clave más corta y devuelve `JwtError::WeakKey`, y `decode` hace lo mismo (una clave corta es adivinable, y una clave HMAC adivinable
   significa tokens falsificables). HS256 es simétrico: cualquiera que tenga el
   secreto de verificación también puede *acuñar* tokens, así que permanece
   dentro de tu frontera de confianza (servicio único / backend compartido). La
   emisión de tokens entre organizaciones requiere RS256/ES256 asimétrico:
   consulta [Claves públicas y JWKS](#claves-públicas-y-jwks).

3. **`alg=none` y la manipulación se rechazan.** `decode` fija HS256 (la
   falsificación clásica «alg: none» se rechaza), y cualquier cambio en la
   cabecera o el payload rompe la firma — verificada por una comparación de
   tiempo constante.

`decode` no admite **ninguna holgura para el desfase de reloj**: `exp`/`nbf` se
comparan con el segundo actual exacto. Si los relojes del emisor y del
verificador se desvían, establece `Validation::leeway`.

---

## Claves públicas y JWKS

Con la característica `jwt-asym`, una clave privada firma y una pública
verifica (RS256, ES256 o EdDSA con Ed25519). Un servicio que solo verifica tiene la clave pública,
así que no puede acuñar tokens. Con `jwt-jwks`, `Jwks` verifica tokens de un
proveedor de identidad contra la URL de su conjunto de claves.

```rust
use rustango::auth::jwt::{decode_with_key, encode_with_key, PrivateKey, PublicKey, Validation};

// Emisor: un PEM PKCS#8 `PRIVATE KEY` (o PKCS#1 `RSA PRIVATE KEY`).
let signing = PrivateKey::from_pem(&private_pem)?.kid("2026-12");
let token = encode_with_key(&claims, &signing)?;

// Verificador: un PEM `PUBLIC KEY`. Una clave RSA verifica RS256, una P-256 ES256,
// una Ed25519 EdDSA.
let key = PublicKey::from_pem(&public_pem)?;
let check = Validation::new().issuer("auth.example.com").audience("api");
let verified = decode_with_key(&token, &key, &check)?;
```

```rust
use rustango::auth::jwt::{Algorithm, Jwks, Validation};

// El conjunto de claves se guarda en caché para todo el proceso, por URL.
let jwks = Jwks::new("https://idp.example.com/.well-known/jwks.json")
    .algorithms([Algorithm::Rs256]);   // opcional: RS256, ES256 y EdDSA por defecto
let check = Validation::new()
    .issuer("https://idp.example.com/")
    .audience("my-api")
    .leeway(Duration::from_secs(30));
let claims = jwks.decode(&token, &check).await?;
```

La clave siempre elige el algoritmo: se rechaza un token cuyo `alg` no es el
de su clave. En un key set, una clave Ed25519 es una clave `OKP` con
`crv: Ed25519`.

- **Fijación del algoritmo.** Un verificador acepta solo sus propios
  algoritmos: una clave pública el suyo, `Jwks` los que indiques. Cualquier
  otra cabecera `alg`, incluidos `none` y HS256, es `JwtError::UnsupportedAlg`.
  Una clave pública nunca se usa como secreto HMAC.
- **Rotación de claves.** El conjunto se guarda en caché durante su
  `Cache-Control: max-age` (de 5 minutos a 1 día, 1 hora si no lo hay). Un
  token con un `kid` desconocido vuelve a descargar el conjunto como mucho una
  vez por minuto; hasta entonces falla con `JwtError::UnknownKey`.
- **Red.** La descarga rechaza hosts privados y de loopback; añade un proveedor
  de identidad interno a `RUSTANGO_OUTBOUND_ALLOW`. Una descarga fallida es
  `JwtError::Key`.
- **Claves.** Las claves RSA necesitan 2048 bits o más. Convierte antes una
  `EC PRIVATE KEY` SEC1: `openssl pkcs8 -topk8 -nocrypt -in ec.pem`.

---

## Inspeccionar sin verificar

`decode_unverified` lee el payload **sin** comprobar la firma ni la expiración —
útil solo para echar un vistazo a un claim (p. ej. un id de clave) para poder
elegir el secreto correcto, y luego llamar a `decode` de verdad.

```rust
let peek = rustango::auth::jwt::decode_unverified(&token)?;   // NO fiable
let kid = peek.get::<String>("key_id");   // tu propio claim, fijado al emitir
// ... busca el secreto para `key_id`, luego verifica correctamente:
let claims = decode(&token, &resolved_secret)?;
```

Solo lee los claims del payload. La cabecera JOSE, y por tanto un `kid` de
cabecera, no se devuelve: pon tu propio claim de id de clave en el token si
rotas secretos.

**Nunca autorices sobre la salida de `decode_unverified`** — no lleva ninguna
garantía de integridad.

---

## Notas y límites

- **HS256 por defecto** — `encode` / `decode` usan un único secreto compartido.
  RS256, ES256, EdDSA y JWKS son opcionales (`jwt-asym`, `jwt-jwks`): añaden `ring`, y
  `jwt-jwks` un cliente HTTP.
- **Sin estado = no revocable.** Un JWT simple es válido hasta `exp`. Si
  necesitas «cerrar sesión ahora» / revocación por token, usa la
  [API de autenticación JWT](auth-jwt-api.md) (lista de bloqueo JTI) o una
  [Sesión](auth-sessions.md) (elimina la entrada del servidor).
- **Mantén `exp` corto** para los access tokens (minutos). Los JWT simples de
  larga duración son un riesgo precisamente porque no se pueden revocar.
- Combina la emisión con [Contraseñas](auth-passwords.md) (verificar, luego
  emitir) y protege las rutas de la API mediante el `JwtBackend` de la [cadena de
  backends de autenticación](auth-backends.md).


---

## Véase también

- [API de autenticación JWT](auth-jwt-api.md)
- [Backends de autenticación](auth-backends.md)
- [Claves de API](auth-api-keys.md)
- [Sesiones](auth-sessions.md)
