# API de autenticación JWT

El módulo [JWT independiente](auth-jwt.md) firma y verifica un solo token. Una
API real necesita todo el **ciclo de vida**: un token de *acceso* de corta
duración, un token de *refresco* de larga duración, rotación en el refresco, y
**revocación** para el cierre de sesión. **Rustango** lo entrega como
`JwtLifecycle` — y un router listo para usar que monta por ti
`POST /api/auth/login`, `/refresh`, `/logout`, y `GET /me`.

[![API de autenticación JWT: login emite un par access+refresh, refresh rota y pone en lista negra el token antiguo, logout revoca a través de un almacén de JTI](../img/auth-jwt-api.png)](../img/auth-jwt-api.png)

> **Fuente:** `rustango::tenancy::jwt_lifecycle` (`JwtLifecycle`, `JwtTokenPair`,
> `JwtClaims`) y `rustango::tenancy::auth_routes` (`JwtAuth`, `Config`) +
> `rustango::auth::jti_store` (`JtiStore`, `CacheJtiStore`, `InMemoryJtiStore`) — tras `jwt` +
> `tenancy`.
>
> **Versión ejecutable:** el motor de tokens está cubierto por el test
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_jwt_api.rs) —
> `cargo test -p auth_demo --test auth_jwt_api`. Los endpoints HTTP están
> delimitados por tenant y se ejercitan de extremo a extremo por el propio
> `crates/rustango/tests/tenant_auth_live.rs` del framework.

> **¿Algún término te resulta nuevo?** *token de acceso/de refresco*,
> *rotación*, *revocación* — consulta el [glosario](glossary.md).

> Complemento en profundidad de la sección «Emitir y renovar JWT» de la
> [Guía de seguridad](security.md). Para un solo token gestionado manualmente,
> consulta en su lugar [JWT (independiente)](auth-jwt.md).

---

## Tabla de contenidos
- [El router integrado](#el-router-integrado) · [El cableado](#el-cableado)
- [El motor de tokens](#el-motor-de-tokens-jwtlifecycle) · [Refresco y rotación](#refresco-y-rotación)
- [Revocación y el almacén de JTI](#revocación-y-el-almacén-de-jti) · [Claims personalizados](#claims-personalizados)
- [Notas y límites](#notas-y-límites)

---

## El router integrado

`JwtAuth::router()` monta los cuatro endpoints estándar contra la tabla
`rustango_users` propia de cada tenant — las ~50 líneas de boilerplate de login
que todo proyecto reescribe de otro modo:

| Método | Ruta | Cuerpo / Auth | Devuelve |
|---|---|---|---|
| POST | `/api/auth/login` | `{username, password}` | `{access, refresh, user}` |
| POST | `/api/auth/refresh` | `{refresh}` | `{access, refresh}` |
| POST | `/api/auth/logout` | `Authorization: Bearer <access>` + `{refresh}` opcional | `204` (revoca ambos JTI) |
| GET | `/api/auth/me` | `Authorization: Bearer <access>` | `{user_id, username, is_superuser}` |

Login verifica la contraseña con [argon2id](auth-passwords.md), luego emite un
par. Una contraseña incorrecta, un usuario desconocido y una cuenta inactiva
reciben el mismo `401 invalid credentials`, así el endpoint no revela cuentas.
Los logins comparten los límites de tasa y el bloqueo de cuenta del login del
admin del tenant: por encima del límite la respuesta es `429`, y `503` cuando
el hash de contraseñas está saturado. `/me` responde `403` para una cuenta
inactiva. Un refresh o logout que el store JTI no pudo registrar responde `503`
con `Retry-After`. Las rutas, los TTL y la clave de firma son configurables mediante
`Config`.

## El cableado

```rust
use axum::middleware::from_fn_with_state;
use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};

let auth = JwtAuth::new(Config::default());
rustango::manage::Cli::new()
    .tenancy()
    .api(my_app::urls::api()
        .layer(from_fn_with_state(auth.clone(), require_bearer)) // tus rutas
        .merge(auth.router()))                                   // /api/auth/*
    .run()
    .await
```

Con `server::Builder::atomic_requests`, pasa `auth.router()` a
`.auth_routes(..)` en lugar de fusionarlo en `.api()`: las rutas de auth del
framework quedan fuera de la transacción de la petición.

Con `Cli::with_csrf()`, una llamada JSON o Bearer sin cookie al prefijo por
defecto `/api/auth` no necesita token CSRF; consulta [la protección CSRF](security.md)
para la regla y para otro prefijo.

Crea **un solo** `JwtAuth` y pasa clones de él a todas partes. Cada instancia
tiene su propia lista de revocación en memoria: con dos, `require_bearer` no ve
un logout hecho en el router, y el token sigue funcionando hasta que expira. Un
`jti_store` compartido (Redis, base de datos) también elimina esa división.

`require_bearer` y `/me` solo aceptan tokens emitidos por `/login` o `/refresh`,
y los rechazan en cuanto el usuario cierra sesión en cualquier sitio o cambia la contraseña.

`Config::default()` firma con `RUSTANGO_SESSION_SECRET` (la misma clave que la
cookie de sesión del admin, decodificada de base64) y usa TTL de 15 min de
acceso / 7 días de refresco. `JwtAuth::new` hace panic cuando la clave tiene
menos de 32 bytes, así un servidor mal configurado no arranca. `Config` es `#[non_exhaustive]`:
parte de `Config::default()` y encadena un setter `with_<field>` por campo, por
ejemplo `Config::default().with_access_ttl_secs(600)`. Los campos de
`Config`:

| Campo | Por defecto | Significado |
|---|---|---|
| `prefix` | `/api/auth` | prefijo de URL de los cuatro endpoints |
| `access_ttl_secs` | `900` | vida del token de acceso |
| `refresh_ttl_secs` | 7 días | vida del token de refresco |
| `refresh_absolute_ttl_secs` | 30 días | lo máximo que dura un login entre refrescos; debe ser > 0 |
| `refresh_reuse_grace_secs` | `10` | ventana de reintento tras una rotación; `0` trata toda reutilización como robo |
| `refresh_per_minute` | `30` | renovaciones por usuario y minuto en este proceso; por encima un 429; `0` lo desactiva |
| `session_secret` | `None` | clave de firma explícita en lugar de `RUSTANGO_SESSION_SECRET` |
| `jti_store` | `None` | almacén de revocación; `None` es un `DbJtiStore` sobre el registro de la petición |
| `issuer` | `None` | `iss` escrito en cada token y exigido al verificar |
| `audience` | `None` | `aud` escrito en cada token y exigido al verificar |
| `extra_claims` | `None` | hook que añade claims a ambos tokens en el login y en cada refresco |

`extra_claims` recibe un `ClaimsContext` (`user_id`, `username`,
`is_superuser`, `tenant_slug`). Devolver un nombre reservado (`sub`, `exp`,
`iat`, `jti`, `typ`, `iss`, `aud`, `kind`) hace fallar el login con `500`; `tenant`, `org_id`,
`pwf`, `sat` y `fam` son del router. Con la característica `config`,
`Config::with_jwt_settings(&settings.auth.jwt)` lee `access_ttl_secs`,
`refresh_ttl_secs`, `issuer` y `audience` de `[auth.jwt]`. Esa sección no tiene
más claves. Un `JwtBackend` que construyes tú también acepta
`with_issuer` / `with_audience`.

Los endpoints se ejecutan bajo el contexto del tenant, así que móntalos en una
aplicación tenancy. Para un tipo de base de datos de tenant distinto del de por
defecto, usa `router_for::<DB>()` y `require_bearer_for::<DB>`.
`auth.lifecycle()` da el `JwtLifecycle` de debajo, y
`auth.verify_for_tenant(bearer, &tenant)` hace las mismas comprobaciones que
`require_bearer` y devuelve el id del usuario.

```sh
# Login → access + refresh
curl -sX POST localhost:8080/api/auth/login \
  -H 'content-type: application/json' \
  -d '{"username":"alice","password":"hunter2hunter"}'

# Llamar a un endpoint protegido
curl localhost:8080/api/auth/me -H "Authorization: Bearer $ACCESS"
```

---

## El motor de tokens (`JwtLifecycle`)

Bajo el router se encuentra `JwtLifecycle` — utilizable directamente si quieres
el ciclo de vida sin la forma HTTP integrada:

```rust
use rustango::auth::jti_store::InMemoryJtiStore;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::tenancy::jwt_lifecycle::JwtLifecycle;
use std::sync::Arc;

// Fuera de `JwtAuth` un lifecycle necesita un almacén, o rechaza todos los tokens.
// InMemoryJtiStore sirve para un proceso; mira la sección del almacén JTI más abajo.
let jwt = JwtLifecycle::new(SessionSecret::try_from(key_bytes)?)
    .with_jti_store(Arc::new(InMemoryJtiStore::new()));

// Login: emitir el par.
let pair = jwt.issue_pair(user_id);
// → pair.access  (TTL corto, enviar en la cabecera Authorization)
// → pair.refresh (TTL largo, almacenar en una cookie HttpOnly / almacenamiento seguro)

// Petición autenticada: verificar el token de acceso.
match jwt.verify_access(&access).await {
    Some(claims) => { /* claims.user_id_in(scope)? es el UserId */ }
    None => { /* 401: inválido, caducado, revocado, o tipo incorrecto */ }
}
```

`JwtLifecycle::new` recibe un `SessionSecret`; `SessionSecret::try_from(bytes)` rechaza una clave de menos de 32 bytes antes de que llegue al ciclo de vida. Los TTL son por defecto 15 min / 7 días; cámbialos con
`.with_access_ttl(secs)` y `.with_refresh_ttl(secs)`.
`issue_access_with(user_id, custom)` emite un token de acceso suelto, sin mitad
de refresco, y `blacklist_size()` informa aproximadamente cuántos JTI están
revocados (`0` para un almacén que no sabe contar).

Los claims llevan su clase en `typ`, un `TokenType` (`jwt_lifecycle::TokenType::Access`
o `Refresh`), no una cadena: compara con esas variantes. `user_id_in(scope)`
devuelve `Result<UserId, ClaimsError>`, y `agent_id_in(scope)` el `AgentId` de un
token de agente. Un token sin `iat` se rechaza en todas partes. Un par de
`refresh` conserva el `iat` del inicio de sesión, así que logout-all y un cambio
de contraseña terminan también una cadena renovada. Los claims propios llamados
`iat`, `tenant`, `org_id`, `kind`, `pwf`, `sat` o `fam` se rechazan; emite un token
ligado a un tenant con `issue_pair_for_tenant` / `issue_access_for_tenant`. Para
emitir un par justo después de un logout-all, usa `issue_pair_for_user` /
`issue_pair_for_tenant_user`.

Los tokens de acceso y de refresco **no son intercambiables** — `verify_access`
rechaza un token de refresco y viceversa, de modo que un token de acceso de corta
duración robado no puede usarse para acuñar nuevos:

```rust
let pair = jwt.issue_pair(UserId::new(42));
assert!(jwt.verify_refresh(&pair.access).await.is_none());
assert!(jwt.verify_access(&pair.refresh).await.is_none());
```

---

## Refresco y rotación

`refresh` intercambia un token de refresco válido por un **nuevo par** y pone en
lista negra el JTI del token de refresco antiguo — expiración deslizante con
tokens de refresco de un solo uso (la reproducción del antiguo se rechaza):

```rust
let pair = jwt.issue_pair(UserId::new(7));
let rotated = jwt.refresh(&pair.refresh).await.expect("refresh ok");
assert_ne!(pair.access, rotated.access);
assert!(jwt.refresh(&pair.refresh).await.is_none());   // el refresh antiguo ya está muerto
```

Por defecto, `refresh` **preserva** los claims personalizados del token. Si los
permisos pueden haber cambiado (rol revocado, alcance degradado), usa
`refresh_with(token, new_claims)` para sustituir un payload nuevo mientras se
sigue poniendo en lista negra el JTI de refresco antiguo. Los claims del
framework (vínculo al tenant, sesión) se conservan.

`POST /api/auth/refresh` añade tres comprobaciones: un cambio de contraseña desde el login
termina la cadena, ninguna cadena dura más que `Config::refresh_absolute_ttl_secs` (30 días)
desde el login, y reenviar un token ya rotado revoca toda la cadena. Un reintento dentro de
unos `Config::refresh_reuse_grace_secs` (10–20 s) tras la rotación solo recibe un 401, así
un cliente honesto que envió dos refrescos sigue conectado; el coste es que un ladrón en esa
ventana no provoca la revocación. La revocación es tan fuerte como el almacén de JTI (uno en
memoria olvida al reiniciar).

---

## Revocación y el almacén de JTI

Cada token lleva un `jti` único. `revoke` lo añade a una lista negra para que las
llamadas `verify_*` posteriores fallen hasta que el token hubiera expirado de
todos modos — esto es lo que llama `POST /api/auth/logout`. Solo comprueba la
firma, así que también acepta un token caducado, y devuelve `false` para un
token que no puede verificar:

```rust
let pair = jwt.issue_pair(UserId::new(1));
assert!(jwt.revoke(&pair.access).await);
assert!(jwt.verify_access(&pair.access).await.is_none());
```

### Envía el token de refresco a `/logout`

Revocar solo el bearer termina un token que habría expirado en minutos de todas
formas. El token de refresco es el que dura días, y puede emitir nuevos tokens
de acceso durante todo su TTL — así que un cierre de sesión que lo deja vivo no
termina la sesión, solo la aplaza:

```jsonc
POST /api/auth/logout
Authorization: Bearer <access>
{ "refresh": "<refresh>" }        // revoca también la mitad de larga duración
```

El cuerpo es opcional, así que los clientes escritos contra el endpoint anterior
siguen funcionando sin cambios — simplemente revocan menos. Envíalo. Ambas
mitades están fijadas al inquilino que llama, de modo que un subdominio no puede
revocar el token de otro.

La lista negra reside en un `JtiStore` intercambiable. El valor por defecto es un `DbJtiStore` (la tabla
`rustango_used_jti` de la base de registry), de modo que un cierre de sesión en una réplica es respetado por todas y
sobrevive a un reinicio. `JwtAuth` y el router MCP lo enlazan a la registry del contexto de tenant que sirven; hasta
que una petición lo hace, el lifecycle rechaza todos los tokens. Un `JwtLifecycle` usado en otro lugar necesita su
propio almacén:

```rust
use rustango::auth::jti_store::JtiStore;
use rustango::tenancy::DbJtiStore;
use std::sync::Arc;

let shared: Arc<dyn JtiStore> = Arc::new(DbJtiStore::new(registry_pool));
let a = JwtLifecycle::new(secret.clone()).with_jti_store(Arc::clone(&shared));
let b = JwtLifecycle::new(secret).with_jti_store(Arc::clone(&shared));

let pair = a.issue_pair(UserId::new(5));
a.revoke(&pair.access).await;
assert!(b.verify_access(&pair.access).await.is_none());   // B ve la revocación de A
```

> `InMemoryJtiStore` es la opción para un solo proceso: olvida las revocaciones al reiniciar, y un token revocado allí
> sigue siendo aceptado en otra réplica.

`DbJtiStore::new(pool).with_spent_cache(capacity)` guarda en memoria hasta `capacity` ids leídos como gastados, de modo
que un token revocado que se presenta otra vez no cuesta ninguna consulta. Un id se mantiene solo mientras su fila
pueda existir (su `exp` más 5 minutos), y una respuesta «no gastado» nunca se guarda en caché. La caché es por proceso.

`CacheJtiStore` guarda los ids gastados en una caché que comparten todas las
réplicas, como Redis: un `add` atómico por id, guardado hasta el `exp` del token
(más 5 minutos por desfase de reloj). Úsalo cuando las réplicas comparten Redis
y escribir en el registro en cada refresh es demasiado. Una caché puede perder
claves (expulsión, reinicio sin persistencia), y un id perdido es un token
revocado que vuelve a valer: quédate con `DbJtiStore` si eso no es aceptable.
`CacheJtiStore::new(cache)` guarda los ids de forma global;
`CacheJtiStore::in_scope(&CacheScope::for_tenant(cache, &tenant))` los guarda bajo el tenant,
así su `purge()` los borra.

`new` e `in_scope` devuelven `UnfitJtiCache` para una caché local al proceso:
`InMemoryCache` expulsa entradas, y un id expulsado es un token que vuelve a
valer. Configura Redis con `maxmemory-policy noeviction` (o una política
`volatile-*` con espacio). Los ids globales se guardan como `~jti:<id>`, una
clave que ninguna clave de la app puede formar.

```rust
use rustango::auth::jti_store::CacheJtiStore;

// La caché instalada con `rustango::cache::configure_shared`; `None` sin ella.
let store = CacheJtiStore::shared().expect("a shared cache");
let jwt = JwtLifecycle::new(secret).with_jti_store(Arc::new(store));
```

### Escribir un almacén duradero

`JtiStore` es asíncrono (desde v0.52), así que una implementación duradera
es una sola consulta — sin volcado en segundo plano ni ventana de convergencia
durante la cual un `jti` revocado siga aceptándose en otra réplica. Ambos métodos
devuelven `JtiFuture<'_, T>` (un future en caja — el trait se usa como
`Arc<dyn JtiStore>`, y un `async fn` nativo en un trait no es compatible con
objetos dyn):

```rust
use rustango::auth::jti_store::{JtiFuture, JtiStore, JtiStoreError};

impl JtiStore for PgJtiStore {
    fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move { self.lookup(jti).await.map_err(JtiStoreError::new) })
    }

    fn mark_used<'a>(&'a self, jti: &'a str, exp_unix: i64) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move {
            // Una escritura condicional — atómica y visible de inmediato para cada réplica.
            // `INSERT … ON CONFLICT DO NOTHING` (o Redis `SET NX`); nunca una lectura seguida de una escritura.
            self.insert_if_absent(jti, exp_unix).await.map_err(JtiStoreError::new)
        })
    }
}
```

`mark_used` DEBE ser atómico: entre llamadas concurrentes para el mismo `jti`,
exactamente una debe obtener `true` — una única escritura condicional
(`INSERT … ON CONFLICT DO NOTHING`, Redis `SET NX`), nunca una lectura seguida de
una escritura. De lo contrario se pierde la garantía de un solo uso de los tokens
de refresco. Devuelve `Err` cuando el backend falla: el framework rechaza entonces el token, así que una caída
nunca se lee como «no revocado». Otros tres métodos tienen valor por defecto: `any_used` (una llamada para varios
ids; el valor por defecto consulta `is_used` por cada uno, así que un almacén de
base de datos debería sobrescribirlo con una sola consulta), `approx_size` (`None`,
lo usa `blacklist_size`) y `is_process_local` (`false`; devuelve `true` solo en
un almacén que no comparte revocaciones, lo que hace que `JwtAuth::new` registre
un aviso).

Como la verificación consulta el almacén, `verify_access`, `verify_refresh`,
`refresh`, `revoke` y los helpers de token de MCP / tenant
(`mcp::verify_agent_token`, `tenancy::auth_routes::JwtAuth::verify_for_tenant`) son todos
`async`. La **expiración se comprueba antes** de consultar el almacén, así que un
token caducado no cuesta ningún viaje de ida y vuelta.

---

## Claims personalizados

Incrusta `roles` / `scope` directamente en el token para que la
verificación no necesite ninguna consulta a la BD. Los nombres que el framework
escribe y en los que confía (`sub`, `exp`, `iat`, `jti`, `typ`, `iss`, `aud`, `tenant`,
`org_id`, `kind`, `pwf`, `sat`, `fam`) se rechazan con
`JwtIssueError::ReservedClaim`. Para ligar un token a un tenant usa
`issue_pair_for_tenant(user_id, &tenant, custom)` o `issue_access_for_tenant`:

```rust
let custom = serde_json::json!({ "roles": ["admin"], "plan": "pro" })
    .as_object().unwrap().clone();
let pair = jwt.issue_pair_with(UserId::new(99), custom)?;

let claims = jwt.verify_access(&pair.access).await.unwrap();
let roles: Vec<String> = claims.get_custom("roles").unwrap();   // ["admin"]
```

Los claims personalizados sobreviven a `refresh` (se trasladan al nuevo par) a
menos que uses `refresh_with`.

---

## Notas y límites

- **Sesiones vs JWT vs esto:** un [JWT](auth-jwt.md) simple no se puede revocar;
  una [Sesión](auth-sessions.md) es revocable pero necesita una consulta al
  almacén por petición; `JwtLifecycle` es el camino intermedio — verificación
  sin estado, más una lista de bloqueo JTI para las revocaciones que realmente
  necesitas (logout, rotación).
- **Los endpoints HTTP están delimitados por tenant.** `JwtAuth::router()` resuelve los
  usuarios mediante el contexto del tenant + `rustango_users`; móntalo en una
  aplicación `.tenancy()`. El motor de tokens (`JwtLifecycle`) en sí no tiene tal
  requisito.
- **Combina esto** con el `JwtBackend` de la [cadena de backends de
  autenticación](auth-backends.md) para autenticar rutas arbitrarias a partir de
  la cabecera `Authorization: Bearer`.
- **Firma HS256**, suelo de clave de 32 bytes — mismo algoritmo y mismas
  restricciones que el [JWT independiente](auth-jwt.md#modelo-de-seguridad).
- **Los tokens son JWTs corrientes**, así que cualquier cosa que verifique un JWT
  puede verificar estos: `jwt.io`, la biblioteca estándar de tu plataforma, una
  pasarela de API, otro servicio al que le entregues un token. Tres segmentos, una
  cabecera JOSE `{"alg":"HS256","typ":"JWT"}`, firmada sobre `header.payload`.

  Un token de dos segmentos (la forma anterior a 0.62, sin cabecera) se rechaza,
  tanto en `JwtLifecycle` como en `JwtBackend`.


---

## Véase también

- [JWT (independiente)](auth-jwt.md)
- [Backends de autenticación](auth-backends.md)
- [Sesiones](auth-sessions.md)
- [Guía de seguridad](security.md)
