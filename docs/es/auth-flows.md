# Flujos de cuenta (restablecimiento, verificación, enlace mágico)

Los flujos que toda aplicación necesita en los márgenes del inicio de sesión: **restablecimiento
de contraseña**, **verificación de correo electrónico** e **inicio de sesión por enlace mágico (sin
contraseña)**. Los tres tienen la misma forma — enviar por correo al usuario un enlace a prueba de
manipulaciones y con tiempo limitado, y luego actuar cuando hace clic en él — y **Rustango** los
construye sobre un mismo sustrato: las **URL firmadas**. Una URL firmada es una URL normal con una
firma HMAC añadida, de modo que el servidor puede confiar en sus parámetros sin almacenar nada.

[![Flujos de cuenta en Rustango: signed_url::sign añade una firma HMAC + caducidad; los tres flujos (restablecimiento de contraseña, verificación de correo, enlace mágico) emiten un enlace, lo envían por correo y lo verifican al hacer clic](../img/auth-flows.png)](../img/auth-flows.png)

> **¿Algún término aquí es nuevo para ti?** *HMAC*, *token*, *caducidad* — consulta el [glosario](glossary.md).

> **Fuente:** `rustango::crypto::signed_url` (`sign`, `verify`, `SignedUrlError`) y
> `rustango::auth::flows` (`PasswordReset`, `EmailVerification`, `MagicLink`,
> `confirm_password_reset_into`) — tras las funcionalidades `signed_url` / `auth_flows`
> (en `batteries`, no en el conjunto por defecto; la confirmación de restablecimiento también necesita `passwords` + un backend de BD).
>
> **Versión ejecutable:** cada fragmento está copiado de
> [`auth_flows_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_flows_doc.rs)
> (`cargo test -p rustango --features sqlite --test auth_flows_doc`).

## Tabla de contenidos

- [URL firmadas: el sustrato](#url-firmadas-el-sustrato)
- [Restablecimiento de contraseña](#restablecimiento-de-contraseña)
- [Verificación de correo electrónico](#verificación-de-correo-electrónico)
- [Inicio de sesión por enlace mágico](#inicio-de-sesión-por-enlace-mágico)
- [Tokens de un solo uso](#tokens-de-un-solo-uso)
- [Ejemplo completo: una sola base de datos](#ejemplo-completo-una-sola-base-de-datos)
- [Lo que aportas tú](#lo-que-aportas-tú)
- [Véase también](#véase-también)

---

## URL firmadas: el sustrato

`sign` añade una firma HMAC-SHA256 (y una caducidad opcional) sobre toda la URL antes del
fragmento: esquema, host, ruta y query. Verifica la URL pública completa, no
`req.uri()` (sin esquema ni host).
`verify` la vuelve a calcular: manipula cualquier parámetro, usa el secreto equivocado o deja que
caduque, y falla.

```rust
use rustango::crypto::signed_url::{sign, verify, SignedUrlError};

let url = "https://app.example.com/files/42?user_id=7";
let signed = sign(url, secret, None);     // None = never expires
assert!(verify(&signed, secret).is_ok());

// Flip any signed byte → InvalidSignature.
let tampered = signed.replace("user_id=7", "user_id=8");
assert_eq!(verify(&tampered, secret), Err(SignedUrlError::InvalidSignature));
```

Añade un TTL y un enlace caducado se rechaza (`sign_at` / `verify_at` toman segundos unix
explícitos para pruebas deterministas):

```rust
use rustango::crypto::signed_url::{sign_at, verify_at, SignedUrlError};

let signed = sign_at(url, secret, Some(100));         // expires at t=100
assert!(verify_at(&signed, secret, 50).is_ok());      // before → ok
assert_eq!(verify_at(&signed, secret, 1000), Err(SignedUrlError::Expired));
```

La query se ordena antes de firmar, así que el orden de los parámetros no importa. Los errores son
`MissingSignature`, `MalformedSignature`, `InvalidSignature`, `Expired`.

---

## Restablecimiento de contraseña

Los asistentes de `auth_flows` envuelven las URL firmadas con una **etiqueta de propósito** (para
que un token de restablecimiento no pueda reproducirse como un enlace mágico) y codifican el
identificador del usuario. `PasswordReset` también incluye un asistente de confirmación que
verifica el token y **rota el hash almacenado** en una sola llamada.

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

> **Las apps multi-tenant deben pasar `&t`** (el `Tenant`, o un `TenantScope`) a la
> confirmación, para que el pool y el ámbito salgan del mismo valor. Un enlace emitido
> para otro ámbito falla con `Err(WrongScope)`. `LinkTarget::audience(SingleDb::new(&pool), "app")` y
> `LinkScope::audience(SingleDb::new(&pool), "app")` son para apps con una sola base de datos de usuarios.

> **Usa esta forma para `rustango_users`.** Las sesiones del framework llevan una
> huella del hash de la contraseña, así que el nuevo hash
> termina toda sesión emitida antes del restablecimiento, incluida la de un
> atacante. También marca `password_changed_at`, que registra el cambio pero no es
> lo que termina las sesiones.

El asistente de confirmación aplica la [política de contraseñas](auth-passwords.md#comprobaciones-de-robustez),
aplica argon2id al nuevo password y lo escribe — rechazando entradas débiles, caducadas,
manipuladas o con el secreto equivocado sin tocar la fila:

```rust
// valid token + strong pw → hash rotated (starts "$argon2…")
// "12345678"               → Err(WeakPassword), nothing written
// user_id tampered         → Err(InvalidSignature), nothing written
```

Es el mismo `passwords::strength_score` que usa el resto del framework, así que una contraseña
rechazada en el registro no puede establecerse restableciéndola.

> `_into` apunta a tu propia tabla/columnas — un `app_users` del inquilino, por
> ejemplo. Solo escribe el hash. Las sesiones que emite el framework terminan con
> ese nuevo hash; una comprobación de sesión que escriba tu app debe comparar
> también el hash, o marcar su propia columna en la misma transacción.

### Haz que el enlace sea de un solo uso

`confirm_password_reset` solo escribe mientras `password_changed_at` sea anterior al enlace,
y actualiza esa columna. Así que cualquier cambio de contraseña, este incluido, invalida todos
los enlaces anteriores: una repetición recibe `Err(Expired)`.

La forma `_into` no tiene esa columna, así que **su enlace sigue siendo
utilizable durante todo su TTL** — incluso después de cambiar la contraseña. Una copia del correo
en un buzón compartido, un mensaje reenviado o un ticket de soporte con el correo pegado es una
toma de control de la cuenta en funcionamiento hasta que el token caduque, en un momento en que el
usuario legítimo ya ha terminado y no tiene motivo para sospechar. Dos clics simultáneos también
pueden pasar ambos la comprobación de fecha.

Pasa una caché y el token se consume en el primer uso:

```rust
use rustango::auth::flows::confirm_password_reset_single_use;

let user_id = confirm_password_reset_single_use(
    &t, &url, "a-brand-new-strong-password", secret, &cache,
).await?;                      // una repetición → Err(AuthFlowError::AlreadyUsed)
```

`_single_use_into` toma la misma tabla/columnas que `_into`. La política de contraseñas se
comprueba *antes* de consumir el token, de modo que una contraseña rechazada no le cuesta el
enlace al usuario.

La marca de usado vive en la caché, no en el token, así que todas las réplicas deben compartir una
caché — dos instancias significan dos listas negras y ninguna aplicación.

---

## Verificación de correo electrónico

`EmailVerification` codifica tanto el identificador del usuario **como** el correo electrónico, de
modo que al verificar recuperas ambos y puedes confirmar que la dirección sigue coincidiendo
(atrapando enlaces enviados antes de un cambio de correo). Aquí no hay ninguna escritura en BD
integrada — tú defines tu propia columna «verificado»:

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

## Inicio de sesión por enlace mágico

`MagicLink` codifica solo el correo electrónico — el usuario hace clic, tú buscas la cuenta y
acuñas una [sesión](auth-sessions.md). Mantén el TTL corto (10–30 min) y hazlo **de un solo uso**
(siguiente sección), ya que el enlace *es* la credencial:

```rust
use rustango::auth::flows::MagicLink;

let url = MagicLink::issue(&scope, callback, &email, secret, Duration::from_secs(900));
mailer.send(&Email::new().to(&email).subject("Your sign-in link").body(&url)).await?;

// On click:
let email = MagicLink::verify_single_use(&scope, &url, secret, &cache).await?;
// → look up the user by email, create a session
```

---

## Tokens de un solo uso

`verify` por sí solo únicamente comprueba firma + caducidad, así que un enlace filtrado es
reproducible hasta que caduca. Para el inicio de sesión y el restablecimiento, prefiere
`verify_single_use(scope, url, secret, &cache)` — registra la firma del token en un `Cache` y rechaza un
segundo uso. Para el restablecimiento en concreto, `confirm_password_reset_single_use` lo hace
dentro de la misma llamada ([arriba](#haz-que-el-enlace-sea-de-un-solo-uso)):

```rust
// first click  → Ok(email)
// same link reused → Err(AuthFlowError::AlreadyUsed)
```

Respáldalo con un caché **compartido** (Redis) en producción para que un token no pueda
reproducirse contra una réplica distinta. La comprobación falla en modo cerrado (un error de caché
o un `NullCache` rechaza en lugar de arriesgar una reproducción). La comprobación es un
`Cache::add` atómico; un `Cache` propio debe implementar `add` de forma atómica, como hacen
todos los backends incluidos.

---

## Ejemplo completo: una sola base de datos

Los tres flujos para una app con una sola base de usuarios, como el blog de
[Primeros pasos, paso 14](getting-started.md#paso-14-registro-inicio-de-sesión-y-autenticación-jwt).
Usa el modelo `ApiUser` de ese paso con dos columnas más: un `email` único y un indicador
`verified`. Añádelas y ejecuta `dbmigrate make` y `dbmigrate apply`.

```rust
#[rustango(max_length = 254, unique)]
pub email: String,

pub verified: bool,
```

Las rutas comparten un estado. `secret` es la clave de tu app, `base` tu dirección pública, y
`cache` debe compartirse entre todas las réplicas (véase
[Tokens de un solo uso](#tokens-de-un-solo-uso)).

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
    link: String, // el enlace completo que abrió el usuario
    password: String,
}
```

**El restablecimiento de contraseña** necesita dos rutas. La primera siempre responde `202`, para que nadie sepa qué correos tienen cuenta:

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
            &format!("{}/auth/reset", s.base), // una página con el formulario de la nueva contraseña
            id,
            &s.secret,
            Duration::from_secs(3600),
        );
        let mail = Email::new()
            .to(user.email.as_str())
            .subject("Reset your password")
            .body(format!("Choose a new password: {link}"));
        let _ = mail.send(&*s.mailer).await; // registra aquí un fallo; no se lo digas a quien llama
    }
    StatusCode::ACCEPTED
}
```

La página tras ese enlace muestra un formulario de nueva contraseña y envía a la segunda ruta la
dirección en la que se abrió, junto con la nueva contraseña. La forma `_single_use_into` apunta a tu
propia tabla y consume el enlace en el primer uso:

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
        // Contraseña débil: el enlace sigue valiendo, pide una mejor.
        Err(rustango::auth::flows::AuthFlowError::WeakPassword(_)) => StatusCode::UNPROCESSABLE_ENTITY,
        // Caducado, reutilizado, manipulado o de otro ámbito.
        Err(_) => StatusCode::BAD_REQUEST,
    }
}
```

**La verificación de correo** envía el enlace tras el registro. Al hacer clic, comprueba que la dirección sigue siendo la de la fila y marca el indicador:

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
    // Verifica la URL pública completa, no solo la ruta.
    let url = format!("{}{}", s.base, uri);
    let Ok((id, email)) =
        EmailVerification::verify_single_use(&s.scope(), &url, &s.secret, &s.cache).await
    else {
        return StatusCode::BAD_REQUEST;
    };
    // El correo del enlace debe seguir siendo el de la fila.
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

**El enlace mágico** tiene la misma forma. El clic demuestra que el usuario posee la dirección:
busca al usuario e inicia una sesión o un token, como el manejador de login del paso 14:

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
    // Emite aquí el token o la sesión, como el manejador de login del paso 14.
    Ok(Json(serde_json::json!({ "username": user.username })))
}
```

Móntalas:

```rust
let app = Router::new()
    .route("/auth/reset-request", post(request_reset))
    .route("/auth/reset", post(confirm_reset))
    .route("/auth/verify", get(verify_email))
    .route("/auth/magic-request", post(request_magic_link))
    .route("/auth/magic", get(magic_login))
    .with_state(state);
```

Las llamadas de flujo de estas rutas las ejercita [`auth_flows_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_flows_doc.rs).

---

## Lo que aportas tú

El framework emite/verifica los tokens y (para el restablecimiento) escribe el hash; tu aplicación
aporta el resto:

- Un **secreto** (una clave de aplicación estable; 32 bytes por convención).
- Un **mailer** para enviar los enlaces — `rustango::email` incluye `ConsoleMailer`,
  `FileMailer`, `NullMailer`, `InMemoryMailer` (útil en pruebas) y, con la feature
  `email-smtp`, `SmtpMailer`.
- Una **tabla de usuarios** con las columnas que cada flujo necesita (correo para la búsqueda de
  verificación/enlace mágico; una columna de hash de contraseña para el restablecimiento; una
  columna «verificado» que es tuya).
- Las **rutas de callback** que reciben el clic y la acuñación de sesión para el inicio de sesión
  por enlace mágico.

---

## Véase también

- [Contraseñas](auth-passwords.md) — el hashing que rota el restablecimiento.
- [Sesiones](auth-sessions.md) — lo que el inicio de sesión por enlace mágico crea al tener éxito.
- [Firma de peticiones HMAC](auth-hmac.md) — la misma primitiva HMAC, aplicada a peticiones de API
  en lugar de a URL.
- [Guía de seguridad](security.md) — la lista de endurecimiento más amplia.
