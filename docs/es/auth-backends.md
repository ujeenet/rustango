# Backends de autenticación

Un **backend de autenticación** responde a una única pregunta: *dada una petición
entrante, ¿quién es el usuario?* **Rustango** te permite apilar varios — HTTP
Basic, clave de API, JWT — en una cadena que el middleware de autenticación
prueba en orden, de modo que una misma aplicación puede aceptar humanos y
máquinas en las mismas rutas. La cadena no es más que una lista de configuración,
cableada a axum. Combínalo con `require_auth` / `require_perm` para restringir
rutas y el extractor `CurrentUser` para leer el resultado.

[![Backends de autenticación en Rustango: una petición fluye por una cadena de backends (ModelBackend, ApiKeyBackend, JwtBackend); el primero que reconoce la credencial gana e inyecta CurrentUser, luego require_perm comprueba un codename](../img/auth-backends.png)](../img/auth-backends.png)

> **¿Algún término aquí es nuevo para ti?** *Backend*, *middleware*, *extractor*,
> *codename de permiso* — consulta el [glosario](glossary.md).

> **Fuente:** `rustango::tenancy::auth_backends` (`AuthBackend`, `ModelBackend`,
> `ApiKeyBackend`, `JwtBackend`, `AuthError`) y
> `rustango::tenancy::RouterAuthExt`, `rustango::auth::{AuthenticatedUser, CurrentUser}` — detrás de la característica
> `tenancy`.
>
> **Versión ejecutable:** cada fragmento está copiado de
> [`auth_backends_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_backends_doc.rs)
> (`cargo test -p rustango --features sqlite,tenancy --test auth_backends_doc`).

## Tabla de contenidos

- [La cadena](#la-cadena) · [Los backends integrados](#los-backends-integrados)
- [Restringir rutas: require_auth](#restringir-rutas-require_auth)
- [Leer el usuario: CurrentUser](#leer-el-usuario-currentuser)
- [Permisos: require_perm](#permisos-require_perm)
- [Véase también](#véase-también)

---

## La cadena

Pasas a `require_auth` un `Vec<Arc<dyn AuthBackend>>`. En cada petición, el
middleware los prueba **en orden**:

- el **primer** backend que reconoce la credencial gana (devuelve el usuario);
- un backend que no la reconoce devuelve «ninguno» y se prueba el siguiente;
- si un backend falla de forma dura, la cadena se detiene con ese error: una
  cuenta inactiva con una credencial *válida* da `403`, un bloqueo `429` (o `503`
  si el hash de contraseñas está saturado), un token inválido `401`;
- si ninguno coincide, la petición recibe `401` (con `require_auth`) o continúa
  de forma anónima (con `optional_auth`).

```rust
use std::sync::Arc;
use rustango::tenancy::auth_backends::{ApiKeyBackend, AuthBackend, ModelBackend};

let backends: Vec<Arc<dyn AuthBackend>> = vec![
    Arc::new(ModelBackend),    // HTTP Basic  → humans
    Arc::new(ApiKeyBackend),   // Bearer key  → machines
];
```

---

## Los backends integrados

| Backend | Credencial que lee | Identifica a un usuario por |
|---|---|---|
| `ModelBackend` | `Authorization: Basic <base64(user:pass)>` | nombre de usuario + verificación de contraseña argon2id contra `rustango_users` |
| `ApiKeyBackend` | `Authorization: Bearer <prefix.secret>` | la tabla `rustango_api_keys` (véase [Claves de API](auth-api-keys.md)) |
| `JwtBackend` | `Authorization: Bearer <jwt>` | un token HS256 firmado (véase [JWT](auth-jwt.md)) |

`ApiKeyBackend` y `JwtBackend` leen ambos `Bearer` y desambiguan por la forma (el
primer segmento separado por punto de una clave de API tiene exactamente 8
caracteres). Un valor `Bearer` con forma de JWT que falla la verificación es un
`401` firme, no un paso al siguiente backend. `ModelBackend` cuenta las contraseñas
erróneas por tenant, IP y usuario; los intentos repetidos reciben `429`. Construye `JwtBackend` con un secreto de **al menos 32 bytes**
(recibe un `SessionSecret`; `SessionSecret::try_from(bytes)` rechaza una clave más corta):

```rust
use rustango::auth::signed_cookie::SessionSecret;
use rustango::tenancy::auth_backends::JwtBackend;

let backends: Vec<Arc<dyn AuthBackend>> = vec![
    Arc::new(ModelBackend),
    Arc::new(JwtBackend::new(SessionSecret::try_from(jwt_key_bytes)?)),
];
```

En una ruta de tenant, los claims `tenant` y `org_id` del token deben coincidir con el tenant resuelto, y
los tokens de agente MCP (claim `kind`) se rechazan. Emite con el login de `JwtAuth` o
`JwtBackend::issue_for_tenant`; los tokens de `issue` solo valen sin tenant resuelto.
Justo después de un logout-all, emite con `issue_for_user` / `issue_for_tenant_user`:
un token de `issue` de ese segundo se rechaza.

`JwtBackend` acepta los tokens de acceso que emite `JwtLifecycle` y rechaza sus
tokens de refresco — ambos son idénticos en el cable salvo por `typ`, así que un
token de refresco presentado como bearer sería una credencial de acceso con días
de vida en lugar de minutos. Sus tokens llevan `iat`, así que también terminan con un
logout-all y un cambio de contraseña; para una ruta de tenant emítelos con
`issue_pair_for_tenant`. Justo después de un logout-all, emítelos con
`issue_pair_for_user` / `issue_pair_for_tenant_user`. Un token sin `iat` se rechaza.

**La revocación está activada por defecto.** Como un `JwtLifecycle` por defecto,
`JwtBackend` consulta el registro del contexto de tenant de la petición (un `EXISTS`
indexado por token con `jti`), así que un token revocado por `/api/auth/logout` se
rechaza al instante. Fuera de una petición de tenant, todo token con `jti` se rechaza
hasta que pases un almacén, que debe ser el mismo del ciclo de vida:

```rust
use rustango::auth::jti_store::JtiStore;
use rustango::tenancy::DbJtiStore;

let shared: Arc<dyn JtiStore> = Arc::new(DbJtiStore::new(registry_pool));
let lifecycle = JwtLifecycle::new(secret.clone()).with_jti_store(Arc::clone(&shared));
let backend = JwtBackend::new(secret).with_jti_store(Arc::clone(&shared));
```

Debe ser el *mismo* almacén. Conectar dos instancias parece configurado y no
aplica nada: el cierre de sesión escribe en uno y la verificación lee el otro.
Consulta [revocación y el almacén de JTI](auth-jwt-api.md#revocación-y-el-almacén-de-jti).

Escribe un backend personalizado implementando el trait (un único método async
que inspecciona los `Parts` de la petición y devuelve `Option<AuthenticatedUser>`):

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

## Restringir rutas: require_auth

`RouterAuthExt` añade el middleware. `require_auth` rechaza las peticiones
anónimas con `401`; `optional_auth` las deja pasar (de modo que un handler puede
ramificar según con sesión iniciada o no):

```rust
use rustango::tenancy::RouterAuthExt;

let app = Router::new()
    .route("/profile", get(profile))
    .require_auth(backends);           // 401 if no backend matches
```

El pool de base de datos sale del tenant resuelto para **cada petición**, así que la credencial de un tenant nunca autentica en otro. Monta la capa de tenancy por fuera de estas. Sin contexto de tenant en las extensiones de la petición, fallan en modo cerrado con un `500` en vez de adivinar una base de datos.

Comportamiento verificado:

```rust
// no credentials               → 401
// Basic alice:<correct>        → 200
// Basic alice:<wrong>          → 401   (no backend accepted; no enumeration)
// Bearer <valid api key>       → 200
```

---

## Leer el usuario: CurrentUser

Los handlers leen el usuario autenticado con el extractor `CurrentUser`. Es
infalible — `Some(user)` cuando un backend resolvió uno, `None` en caso
contrario:

```rust
use rustango::auth::CurrentUser;

async fn profile(CurrentUser(user): CurrentUser) -> Response {
    match user {
        Some(u) => format!("hello {}", u.username()).into_response(),
        None    => StatusCode::UNAUTHORIZED.into_response(),
    }
}
```

> **Trampa:** como `CurrentUser` es infalible, olvidar `require_auth` no provoca
> un fallo de compilación — cada petición simplemente ve `None`. Detrás de
> `require_auth`, las peticiones anónimas ya reciben `401`, así que `user`
> siempre es `Some` ahí.

---

## Permisos: require_perm

`require_perm` restringe una ruta a un **codename** de permiso
(`{table}.{action}`, p. ej. `post.add`). Aplícalo al subrouter interno y
`require_auth` al externo, de modo que el usuario se resuelva *antes* de
comprobar el permiso:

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

Resolución: un **superusuario** (activo) pasa todo; un usuario **desactivado** es
denegado incluso con concesiones; una anulación explícita por usuario prevalece
sobre las concesiones de rol; en caso contrario, cualquier rol que el usuario
posea que conceda el codename pasa. Concede con
`set_user_perm` / los roles mediante `create_role` + `assign_role`,
todos en `rustango::auth::permissions` (las tablas de permisos las crea
`ensure_tables`). Reciben un `UserId` / `RoleId` tipado, no un `i64`:

```rust
use rustango::auth::permissions::{assign_role, create_role, set_user_perm, Grantor, RoleId, UserId};

let editor: RoleId = create_role("editor", "", &pool).await?;
assign_role(Grantor::System, user.user_id()?, editor, &pool).await?;
set_user_perm(Grantor::System, UserId::new(42), "post.add", true, &pool).await?;
```

### Quién concede

El primer argumento de cada ayudante de concesión es un `Grantor`:
`grant_role_perm`, `revoke_role_perm`, `assign_role`, `remove_role`,
`set_user_perm`, `clear_user_perm`, sus formas `_for_model`, y
`assign_role_tx` / `remove_role_tx` (estos dos toman primero `tx`, luego el
grantor).

- `Grantor::System` es código de la app, un seed o un job. Es de confianza y no se comprueba.
- `Grantor::User(id)` es un usuario conectado que actúa a través de tu código. Un superusuario pasa. Cualquier otro concede o revoca solo los codenames que tiene, asigna solo roles cuyos codenames tiene todos, y nunca cambia sus propios roles o permisos.

Un cambio rechazado devuelve `TenancyError::GrantRefused(GrantRefusal)`. Las
variantes de `GrantRefusal` son `NotHeld { codename }`, `OwnGrants`,
`Unidentified`, `Managed { name }`, `Unmanaged { name }`, `ManagedElsewhere`
(una fuente de la app sustituye las tablas del framework) y `UnknownCodename { codename }`
(ningún modelo ni vista del admin lo tiene). El admin aplica la
misma regla y responde 403 (`AdminError::GrantRefused`).

```rust
use rustango::auth::permissions::{assign_role, Grantor};
use rustango::tenancy::TenancyError;

match assign_role(Grantor::User(acting_user), target, role, &pool).await {
    Err(TenancyError::GrantRefused(why)) => eprintln!("refused: {why}"),
    other => other?,
}
```

`assign_role_tx` y `remove_role_tx` devuelven `TenancyError`, como las demás
funciones de permisos. Úsalas para cambiar un rol dentro de tu propia transacción.

Cada cambio de roles, permisos de rol, roles de usuario y permisos de usuario
escribe una fila de auditoría en la misma transacción. La fila nombra al
grantor. `ensure_tables` crea también la tabla de auditoría.

### Roles gestionados

Un rol tiene una marca `managed`. `create_role`, `get_or_create_role` y el verbo
`create-role` crean roles gestionados. `get_or_create_role` y los mapeos de roles
SSO usan un rol por nombre solo si está gestionado. Un rol no gestionado con ese
nombre se rechaza con `GrantRefusal::Unmanaged`, porque cualquier usuario del
admin pudo crearlo. Solo un superusuario puede crear, renombrar, borrar o
cambiar un rol gestionado en el admin.

Los roles anteriores a 0.95.0 no están gestionados. Adopta una vez, tras
`migrate`, cada rol que nombren tus seeds o mapeos SSO:

```rust
use rustango::auth::permissions::adopt_role;

let editor: RoleId = adopt_role("editor", &pool).await?;
```

`adopt_role` devuelve `TenancyError::Validation` cuando ningún rol tiene ese
nombre. La forma CLI es `manage adopt-role <tenant> <name>`; véase [manage](manage.md).

### Permisos desde tus propias tablas

Una app con sus propias tablas de roles puede dejar que el motor las lea, sin
copia. Implementa `PermissionSource` y pásalo a `Cli::with_grant_source`, o
llama a `set_grant_source` antes de que algo lea un permiso:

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

- `GrantSource::replace`: solo cuenta la fuente. Las funciones de concesión,
  las tablas de concesión en el admin y los comandos de roles rechazan con
  `GrantRefusal::ManagedElsewhere`. Los ajustes de roles SSO
  (`default_roles`, `role_map`, `role_claims`, `allowed_roles`) y las reglas de
  aterrizaje por rol se rechazan al guardar; `check --deploy` informa de los
  antiguos. También nombra cada tenant cuyas tablas de concesión del
  framework aún tienen filas; `clear-builtin-grants <tenant>` (sin tenant en una base única) las vacía.
- `GrantSource::alongside`: cuentan las tablas del framework y la fuente. Una
  denegación por usuario del framework sigue ganando. Un usuario puede conceder
  lo que la fuente le concede; `assign_role_tx` / `remove_role_tx` solo cuentan
  las tablas del framework.

En ambos modos:

- Lee solo de `q.pool()`, el pool del tenant. Guarda la tabla de concesiones de
  la app en cada tenant, nunca en una tabla de alias compartida: un `UserId`
  solo vale en su tenant.
- Un usuario inactivo no tiene nada, y no se consulta la fuente. El superuser
  viene de `rustango_users.is_superuser`, nunca de la fuente.
- Un error de la fuente nunca permite: los gates responden 503.
- Defínela una vez, antes de la primera lectura de permisos. Las llamadas
  posteriores devuelven `GrantSourceError::AfterFirstRead` o `AlreadySet`.
- El personal del admin (`admin-staff`) siempre usa sus propias tablas.
- `TwoTenants::assert_source_is_tenant_scoped` comprueba que una fuente lee el pool recibido.
- Una fuente lenta retiene su petición; monta `middleware::request_timeout` para acotarla.

**Errores.** Un error SQL se convierte en `TenancyError` con `?`. Envuelve
cualquier otro fallo (una caché, LDAP, HTTP) como
`TenancyError::PermissionSource(PermissionSourceError::new(e))`. En ambos casos la
comprobación falla cerrada.

**Tenancy.** En modo base de datos `q.pool()` es la base propia del tenant. En
modo esquema es el pool del tenant, cuyo rol de login no puede leer tablas del
registro, así que una fuente que lee una falla cerrada. En una base única (sin
tenancy) es el pool de la app.

**Backends.** La fuente funciona igual en PostgreSQL, MySQL y SQLite. Sus
codenames se comparan exactamente, sea cual sea la collation de la columna.

### Comprobar varios codenames

`has_perm` comprueba un codename. `has_any_perm(uid, &["a", "b"], &pool)` y
`has_all_perms(uid, &[..], &pool)` comprueban varios; una lista vacía es
`false`. Todos comparten una sola lectura de los codenames del usuario por
petición. Los codenames se comparan exactamente en cada backend, MySQL incluido:
escribe cada uno siempre igual.

`ViewSet` y las vistas de plantilla leen el mismo usuario para sus codenames,
pero solo en `tenant_router`. En un `.router(..)` con pool fijo rechazan al
usuario que resolvieron estos backends (`403`): ese pool no guarda usuarios de ningún tenant.

---

## Véase también

- [Claves de API](auth-api-keys.md) y [JWT](auth-jwt.md) — las credenciales que
  `ApiKeyBackend` / `JwtBackend` consumen.
- [Contraseñas](auth-passwords.md) — el hashing contra el que `ModelBackend`
  verifica.
- [Decoradores de acceso](auth-decorators.md) — restricción por handler con
  `login_required` / `permission_required`, la alternativa de estilo decorador a
  `require_auth`/`require_perm`.
- [Sesiones](auth-sessions.md) — autenticación basada en cookies para
  navegadores.
