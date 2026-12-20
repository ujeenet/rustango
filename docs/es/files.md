# Archivos, subidas y medios

Casi toda aplicación almacena archivos de usuario — avatares, adjuntos, informes exportados,
imágenes. **Rustango** te ofrece un trait `Storage` con backends intercambiables (disco
local, almacenamiento de objetos compatible con S3, en memoria para pruebas), un ayudante de
**subida** multipart seguro con guardas de tamaño/tipo, y — cuando necesitas una
biblioteca de medios rastreada — un `MediaManager` respaldado por base de datos con URLs
prefirmadas. Escribe tu código una sola vez contra el trait; cambia de disco local a S3 con un
cambio de una línea.

[![Archivos en Rustango: una subida multipart se comprueba en tamaño y extensión y luego se escribe a través del trait Storage; el mismo trait respalda disco local, S3 y memoria, y url() devuelve una dirección pública](../img/files.png)](../img/files.png)

> **¿Nuevo con algún término aquí?** *backend de almacenamiento*, *multipart*, *almacenamiento de
> objetos*, *URL prefirmada* — ver el [glosario](glossary.md).

> **Fuente:** `rustango::storage` (`Storage`, `LocalStorage`, `InMemoryStorage`,
> `s3::S3Storage`, `azure::AzureBlobStorage`, `StorageRegistry`, `BoxedStorage`), `rustango::storage::uploads` (`save_uploads`,
> `UploadConfig`, `sanitize_filename`), y `rustango::media`
> (`Media`, `MediaManager`) — tras las características `storage` / `uploads` / `storage-s3` /
> `storage-azure` / `media` (todas activadas por defecto).
>
> **Versión ejecutable:** los snippets de Storage + guardas de subida se copian de
> [`files_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/files_doc.rs)
> (`cargo test -p rustango --test files_doc`); el flujo multipart `save_uploads` de
> extremo a extremo se somete a prueba mediante los tests internos en
> `crates/rustango/src/storage/uploads.rs`, y la biblioteca de medios mediante
> [`media_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/media_sqlite_live.rs).

## Tabla de contenidos

- [Paso 1 — Elige un backend de almacenamiento](#paso-1--elige-un-backend-de-almacenamiento)
- [Paso 2 — Guarda, carga y sirve archivos](#paso-2--guarda-carga-y-sirve-archivos)
- [Paso 3 — Acepta una subida](#paso-3--acepta-una-subida)
- [Subir un avatar de principio a fin](#subir-un-avatar-de-principio-a-fin)
- [Nombres de archivo seguros](#nombres-de-archivo-seguros)
- [Producción: almacenamiento compatible con S3](#producción-almacenamiento-compatible-con-s3)
- [Producción: Azure Blob Storage](#producción-azure-blob-storage)
- [Archivos grandes: transmítelos en streaming](#archivos-grandes-transmítelos-en-streaming)
- [Varios discos desde la configuración](#varios-discos-desde-la-configuración)
- [La biblioteca de medios](#la-biblioteca-de-medios)
- [Archivos estáticos: nombres con hash, SRI e imágenes en un solo archivo](#archivos-estáticos-nombres-con-hash-sri-e-imágenes-en-un-solo-archivo)
- [Referencia](#referencia)
- [Véase también](#véase-también)

---

## Paso 1 — Elige un backend de almacenamiento

Cada backend implementa el mismo trait `Storage`, de modo que tu código nunca nombra el tipo
concreto — sostiene un **`BoxedStorage`** (`Arc<dyn Storage>`):

```rust
use rustango::storage::{BoxedStorage, LocalStorage};
use std::path::PathBuf;
use std::sync::Arc;

let storage: BoxedStorage = Arc::new(LocalStorage::new(PathBuf::from("./uploads")));
```

| Backend | Característica | Úsalo para |
|---|---|---|
| `LocalStorage` | `storage` | despliegues de un solo servidor — archivos en disco local |
| `S3Storage` | `storage-s3` | producción — almacenamiento de objetos S3 / R2 / B2 / MinIO |
| `AzureBlobStorage` | `storage-azure` | producción — Azure Blob Storage (Azurite en desarrollo) |
| `InMemoryStorage` | `storage` | pruebas — un `HashMap`, nunca toca el disco |

---

## Paso 2 — Guarda, carga y sirve archivos

El trait son cuatro métodos async, indexados por una ruta en forma de cadena. `save` escribe
bytes, `load` los vuelve a leer, más `exists` / `delete`:

```rust
use rustango::storage::{Storage, InMemoryStorage};

let store = InMemoryStorage::new();
store.save("avatars/7.png", &png_bytes).await?;
assert!(store.exists("avatars/7.png").await?);
let bytes = store.load("avatars/7.png").await?;
store.delete("avatars/7.png").await?;
```

**Servir el archivo.** Adjunta una URL base (tu CDN o host estático) y `url(key)`
construye la dirección pública que almacenas en el modelo y entregas al navegador:

```rust
let store = LocalStorage::new("./uploads".into())
    .with_base_url("https://cdn.example.com/uploads");

store.url("docs/report.pdf");   // Some("https://cdn.example.com/uploads/docs/report.pdf")
```

Sin una URL base, `url()` devuelve `None`. Entonces sirve la carpeta con
`Cli::with_uploads` ([ejemplo del avatar](#subir-un-avatar-de-principio-a-fin)) o
transmite los bytes con tu propio handler ([Archivos grandes](#archivos-grandes-transmítelos-en-streaming)).
`LocalStorage` también protege contra el path traversal en las claves.

**Listar archivos.** `list(prefix, after, limit)` da una *página*: hasta `limit`
archivos (de 1 a 1000) cuya clave empieza por `prefix`, en orden de clave. Una
página es como una página de la guía telefónica: `next` dice dónde empieza la
siguiente. Pásalo de vuelta como `after`; `None` significa que era la última.

```rust
// Every file under "invoices/2026/", 100 at a time.
let mut after: Option<String> = None;
loop {
    let page = store.list("invoices/2026/", after.as_deref(), 100).await?;
    for obj in &page.objects {
        println!("{} {} bytes, changed {:?}", obj.key, obj.meta.size, obj.meta.last_modified);
    }
    match page.next {
        Some(next) => after = Some(next),
        None => break,
    }
}
```

Todos los backends incluidos pueden listar: `LocalStorage`, `InMemoryStorage`,
`S3Storage` (necesita `s3:ListBucket`) y `AzureBlobStorage`. Un backend escrito
por ti devuelve un error ("this backend cannot list objects") hasta que añadas
`list`. Trata `next` como texto opaco: cada backend escribe el suyo,
así que pásalo solo al mismo backend, con el mismo prefijo, que lo dio. Un prefijo
que saldría de la raíz, como `../`, se rechaza con `InvalidPath`. `LocalStorage`
recorre la carpeta que nombra el prefijo en cada página, así que deja las
carpetas muy grandes en S3 o Azure.

Cada archivo listado, y `metadata(key)`, tiene un `ObjectMeta`: `size`,
`content_type`, `etag` (una marca de versión que cambia cuando cambia el
archivo), `last_modified` y `metadata`, los pares nombre-valor propios del
archivo (S3 `x-amz-meta-*`, Azure `x-ms-meta-*`, nombres en minúsculas). Los
discos local y en memoria no tienen `etag` ni `metadata`; un listado de S3 no
trae tipo ni metadatos, así que llama a `metadata(key)` si los necesitas.

---

## Paso 3 — Acepta una subida

`save_uploads` consume un cuerpo `Multipart` de axum, valida cada archivo contra un
`UploadConfig`, y escribe los supervivientes en tu `Storage` — en streaming, de modo que un archivo
sobredimensionado se rechaza a mitad de transferencia en lugar de almacenarse primero en memoria.

```rust
use axum::extract::{Multipart, State};
use axum::http::StatusCode;
use axum::Json;
use rustango::storage::BoxedStorage;
use rustango::storage::uploads::{save_uploads, UploadConfig};

async fn upload(
    State(storage): State<BoxedStorage>,             // router state, see below
    mp: Multipart,                                   // must be the last argument
) -> Result<Json<Vec<String>>, (StatusCode, String)> {
    let cfg = UploadConfig::new("avatars/")          // key prefix
        .max_bytes(2 * 1024 * 1024)                  // reject files over 2 MiB
        .allowed_extensions(&["png", "jpg", "jpeg", "webp"])
        .randomize_filename(true);                   // avoid collisions

    // UploadError is not a response: map it yourself.
    let saved = save_uploads(mp, &cfg, &storage)     // Vec<SavedUpload>
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(saved.into_iter().map(|s| s.key).collect()))
}
```

El almacenamiento llega al handler como estado del router:
`Router::new().route("/upload", post(upload)).with_state(storage)`. El
[ejemplo del avatar](#subir-un-avatar-de-principio-a-fin) de abajo muestra todo el cableado.

Las guardas se aplican (y se verifican): `allowed_extensions` es **insensible a mayúsculas y
minúsculas** (`"PNG"` y `"png"` son lo mismo), y `max_bytes` aborta el stream en cuanto se
excede el tamaño. Los tests internos de `uploads` conducen cuerpos multipart reales y
afirman que los archivos aterrizan en el almacenamiento, que los archivos sobredimensionados se
rechazan y que las extensiones no permitidas se deniegan.

Valores por defecto: `max_bytes` 10 MiB, `max_files` 20, `randomize_filename`
activo (un prefijo UUID en la clave). Sin `allowed_extensions` se acepta cualquier
extensión salvo las que un navegador ejecuta como script (`html`, `svg`, `xml`,
`js`, … — `storage::uploads::ACTIVE_EXTENSIONS`). El primer error detiene el bucle y borra
los archivos ya guardados, así que una petición rechazada no deja nada. Cada
`SavedUpload` lleva `key`, `original_filename`, `content_type` (lo que dice el
cliente — no te fíes) y `size_bytes`. Un cuerpo que pasa el límite de axum
(`DefaultBodyLimit`) da `UploadError::BodyTooLarge`: responde con 413.

```rust
let cfg = UploadConfig::new("avatars/").allowed_extensions(&["PNG", "Jpg"]);
assert!(cfg.allowed_extensions.contains("png"));   // normalized to lowercase
assert!(cfg.allowed_extensions.contains("jpg"));
```

---

## Subir un avatar de principio a fin

Aquí se juntan las piezas en la aplicación de [Primeros pasos](getting-started.md):
un perfil con avatar, una ruta que acepta la imagen y una URL que el navegador
puede cargar. Los archivos van a `./var/uploads` en el disco local.

### 1. Guarda la clave en un modelo

Guarda la clave de almacenamiento, no el archivo ni la URL. Añade un modelo
debajo de `Post` en `src/blog/models.rs`. La línea `use rustango::{Auto, Model};`
del Paso 8 ya lo cubre:

```rust
#[derive(Model, Clone, Debug)]
#[rustango(table = "profiles")]
pub struct Profile {
    #[rustango(primary_key)]
    pub id: Auto<i64>,

    pub user_id: i64,

    // Storage key, e.g. "avatars/3f2c…-me.png". None until the first upload.
    pub avatar_key: Option<String>,
}
```

Después crea la tabla, como en el Paso 9:

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
```

La URL se construye a partir de la clave cuando la necesitas. Si más adelante
mueves los archivos a S3, no cambia ninguna fila.

`avatar_key` no tiene `max_length`, así que es una columna `TEXT`. La clave
conserva el nombre de archivo del cliente, y `save_uploads` no lo acorta, así que
una longitud fija de `VARCHAR` podría quedarse corta.

### 2. Acepta la subida y guarda la clave

El handler necesita dos cosas: el pool de la base de datos y el almacenamiento.
Ponlas en una struct de estado. Añade esto a `src/blog/views.rs`. Omite cualquier
línea `use` que el archivo ya tenga: el mismo `use` dos veces no compila.

```rust
use axum::extract::{Multipart, Path, State};
use axum::http::StatusCode;
use axum::Json;
use rustango::sql::Pool;
use rustango::storage::BoxedStorage;
use rustango::storage::uploads::{save_uploads, UploadConfig};

use crate::blog::models::Profile;

/// What the avatar routes need: the database and the file storage.
#[derive(Clone)]
pub struct AvatarState {
    pub pool: Pool,
    pub storage: BoxedStorage,
}

type HttpError = (StatusCode, String);

fn server_error(e: impl std::fmt::Display) -> HttpError {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// POST /profiles/{id}/avatar with a multipart form that holds one image.
pub async fn upload_avatar(
    State(state): State<AvatarState>,
    Path(id): Path<i64>,
    mp: Multipart,
) -> Result<Json<serde_json::Value>, HttpError> {
    let mut profile = Profile::objects()
        .find(id, &state.pool)
        .await
        .map_err(server_error)?
        .ok_or((StatusCode::NOT_FOUND, "no such profile".to_owned()))?;

    let cfg = UploadConfig::new("avatars/")
        .max_bytes(2 * 1024 * 1024) // 2 MiB
        .max_files(1)
        .allowed_extensions(&["png", "jpg", "jpeg", "webp"]);
    let saved = save_uploads(mp, &cfg, &state.storage)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let Some(file) = saved.into_iter().next() else {
        return Err((StatusCode::BAD_REQUEST, "send one file".to_owned()));
    };

    // Save the key on the row. If that fails, remove the new file.
    let old_key = profile.avatar_key.replace(file.key.clone());
    if let Err(e) = profile.save(&state.pool).await {
        let _ = state.storage.delete(&file.key).await;
        return Err(server_error(e));
    }
    // Nothing points at the old file any more.
    if let Some(old) = old_key {
        let _ = state.storage.delete(&old).await;
    }

    Ok(Json(serde_json::json!({
        "key": file.key,
        "url": state.storage.url(&file.key), // "/uploads/avatars/…-me.png"
    })))
}
```

`find` devuelve `Ok(None)` cuando ninguna fila tiene ese id, y el handler responde
`404`. `save` escribe la fila igual en PostgreSQL, MySQL y SQLite.

`Multipart` viene de la feature `multipart` de axum. La feature `uploads` de
Rustango la activa, así que esto compila tal cual. Añade `"multipart"` a las
features de `axum` en tu `Cargo.toml` de todos modos, para que tu código nombre lo
que usa.

**CSRF y subidas.** Con la capa `csrf` activa, un formulario de subida multipart necesita el token en la cabecera `X-CSRF-Token`: `{{ csrf_input | safe }}` solo se rechaza con `403`, porque `_csrf` solo se lee de cuerpos urlencoded. Lee la cookie `rustango_csrf` en JavaScript y envíala con `fetch`, o fija `hx-headers` con HTMX. Consulta [Seguridad](security.md#protección-contra-csrf).

### 3. Crea el almacenamiento y monta la ruta

Crea el almacenamiento una vez, junto al router que lo usa. Añade esto a
`src/blog/urls.rs`, que ya tiene `use axum::Router;`:

```rust
use std::path::PathBuf;
use std::sync::Arc;

use axum::routing::post;
use rustango::sql::Pool;
use rustango::storage::{BoxedStorage, LocalStorage};

use crate::blog::views::{upload_avatar, AvatarState};

/// The folder that holds uploads, and the URL prefix that serves it.
pub const UPLOAD_DIR: &str = "./var/uploads";
pub const UPLOAD_URL: &str = "/uploads";

pub fn avatar_routes(pool: Pool) -> Router {
    let storage: BoxedStorage = Arc::new(
        LocalStorage::new(PathBuf::from(UPLOAD_DIR)).with_base_url(UPLOAD_URL),
    );
    Router::new()
        .route("/{id}/avatar", post(upload_avatar))
        .with_state(AvatarState { pool, storage })
}
```

Después añade dos líneas a la cadena de `Cli` en `src/main.rs`:

```rust
rustango::manage::Cli::new()
    .api(urls::api())
    // … the lines you already have …
    .nest_with("/profiles", myblog::blog::urls::avatar_routes)
    .with_uploads(myblog::blog::urls::UPLOAD_URL, myblog::blog::urls::UPLOAD_DIR)
    .with_loaded_settings(loaded)
    .run()
    .await
```

`nest_with` construye el router con el pool que abre el servidor, como en el
Paso 12b. Necesita su propio prefijo: un segundo `nest_with("/api", …)` chocaría
con el ViewSet. `with_uploads` sirve los archivos de `./var/uploads` en
`/uploads/…`. Envía HTML, SVG y XML como descargas, para que una página subida no
pueda ejecutar script en tu sitio. `LocalStorage` crea las carpetas en el primer
guardado. El `.gitignore` generado ya deja `var/` fuera de git.

### 4. Pruébalo

Crea primero una fila de perfil, en el admin (Paso 11) o con `save` como en el
Paso 10. Después:

```bash
curl -F "avatar=@me.png" http://localhost:8080/profiles/1/avatar
# {"key":"avatars/3f2c…-me.png","url":"/uploads/avatars/3f2c…-me.png"}

curl -O http://localhost:8080/uploads/avatars/3f2c…-me.png
```

Pon la `url` en un `<img src>`. Un `.gif` recibe `400` con el mensaje
``file extension `gif` not allowed``.

> **Esta ruta no comprueba el login.** Cualquiera puede reemplazar cualquier
> avatar. Antes de publicarla, ponla detrás de tu autenticación y comprueba que el
> usuario con sesión es el dueño del perfil. Ver [Decoradores de acceso](auth-decorators.md).

**Archivos privados.** `with_uploads` sirve cada archivo a cualquiera que tenga la
URL. Para archivos que solo algunos usuarios pueden ver, omite `with_uploads` y la
URL base, y transmite el archivo con un handler que compruebe el acceso antes: el
handler `download` de [Archivos grandes](#archivos-grandes-transmítelos-en-streaming)
es ese handler.

**Más de un servidor.** El disco local sirve para un servidor. Con varios, usa
`S3Storage` o `AzureBlobStorage` con una URL pública; `url()` apunta entonces al
bucket y quitas `with_uploads`. El handler no cambia.

### El límite del cuerpo de la petición

axum limita el cuerpo de una petición a 2 MiB por defecto, y `Multipart` lee bajo
ese límite. El límite cuenta todo el formulario, no un archivo. Así que, sin
cambios, el valor por defecto de 10 MiB de `max_bytes` nunca se alcanza, y un
archivo de casi 2 MiB falla como error de parseo multipart.

Sube el límite con `max_body_bytes` en `config/default.toml`:

```toml
[server]
max_body_bytes = 5242880   # 5 MiB: room for a 2 MiB file and the form
```

o con la variable de entorno `RUSTANGO__SERVER__MAX_BODY_BYTES=5242880`. El `Cli`
la convierte en un `BodyLimitLayer` (`rustango::middleware::body_limit`) sobre la API y sobre
cada router añadido con `nest_with`, y reemplaza el límite de 2 MiB de axum. Una
petición con un `Content-Length` mayor recibe `413 Payload Too Large` antes de que
corra tu handler. Ponlo un poco por encima de tu mayor `max_bytes`.

Para que una ruta acepte más que el resto, dale su propio tope y su propio timeout (`0` significa ninguno, para que una subida lenta no se corte en `request_timeout_secs`). La clave es el patrón de la ruta tal como la registraste, con el prefijo de nest incluido:

```toml
[server]
max_body_bytes = 2097152
request_timeout_secs = 30

[server.routes."/api/uploads"]
max_body_bytes = 1073741824   # 1 GiB on this route only
request_timeout_secs = 0
```

En código son `BodyLimitLayer::new(n).route("/api/uploads", 1 << 30)` y `RequestTimeoutLayer::new(t).exempt("/api/uploads")` (o `.route(pattern, t)`). Con entradas de ruta y sin `max_body_bytes`, las demás rutas conservan los 2 MiB de axum. El timeout termina cuando el handler devuelve su respuesta, así que una descarga en streaming, un stream SSE o un WebSocket tras su upgrade nunca se corta.

El `Cli` lee este ajuste solo cuando tiene tu configuración. El `main.rs` generado
la pasa con `.with_loaded_settings(loaded)`. Sin esa llamada (o
`.with_settings_from_env()`) el valor se ignora, y el servidor registra un aviso
que lo nombra.

---

## Nombres de archivo seguros

Nunca confíes en un nombre de archivo suministrado por el cliente. `sanitize_filename` lo reduce a
un basename seguro — eliminando componentes de directorio (path traversal) y reemplazando
caracteres inseguros:

```rust
use rustango::storage::uploads::sanitize_filename;

sanitize_filename("../../etc/passwd");   // "passwd"   — no traversal
sanitize_filename("my photo!.png");      // "my_photo_.png"
sanitize_filename("");                    // "upload"   — never empty
```

Un nombre de más de 100 bytes (`MAX_FILENAME_BYTES`) se recorta y conserva una
extensión corta. `save_uploads` lo aplica por ti; llámalo directamente solo si construyes claves a mano.

---

## Producción: almacenamiento compatible con S3

Para despliegues multi-servidor, cambia `LocalStorage` por `S3Storage` (tras la
característica `storage-s3`). Habla la API de S3 con un firmante SigV4 hecho a mano, de modo que
funciona con **AWS S3, Cloudflare R2, Backblaze B2 y MinIO**. El trait es
idéntico — solo cambia el constructor:

```rust
use rustango::storage::s3::S3Storage;   // needs the `storage-s3` feature

use rustango::storage::s3::{S3Config, S3Credentials};

let cfg = S3Config::new("my-bucket", "us-east-1")
    .with_endpoint("https://<account>.r2.cloudflarestorage.com"); // R2 / B2 / MinIO; omit for AWS
let creds = S3Credentials::new(access_key_id, secret_access_key);
let storage: BoxedStorage = Arc::new(S3Storage::new(cfg, creds));
// save / load / delete / url — exactly the same calls as LocalStorage
```

Tus handlers y modelos no cambian; solo cambia el cableado en el arranque.

---

## Producción: Azure Blob Storage

`AzureBlobStorage` (tras `storage-azure`) firma las llamadas del servidor con la
Shared Key de la cuenta y entrega URLs SAS de servicio para GET y PUT prefirmados:

```rust
use rustango::storage::azure::{AzureBlobStorage, AzureConfig};

let key = std::env::var("AZURE_STORAGE_KEY")?; // base64, from the portal
let cfg = AzureConfig::new("myaccount", key, "uploads");
// Azurite: cfg.endpoint("http://127.0.0.1:10000/devstoreaccount1")
let storage: BoxedStorage = Arc::new(AzureBlobStorage::new(cfg)?);
```

Con una identidad administrada, identidad de carga de trabajo o un secreto de cliente en lugar de la clave de la cuenta, las llamadas usan tokens Bearer de Entra ID y las URLs prefirmadas son SAS de delegación de usuario, firmadas con una clave de `Get User Delegation Key`. Funciona con el acceso por clave compartida desactivado. Tokens y claves se guardan en caché hasta poco antes de caducar; un 401 obtiene un token nuevo y reintenta una vez (no con un cuerpo en streaming). La identidad necesita `Storage Blob Data Contributor` y `Storage Blob Delegator`. `AzureConfig::token_url` sustituye la URL de metadatos o de inicio de sesión.

```rust
use rustango::azure::AzureIdentity;
use rustango::storage::azure::AzureConfig;

// No account key: a managed identity. Also `AzureIdentity::workload_identity_from_env()?`
// and `AzureIdentity::client_secret(tenant_id, client_id, secret)`.
let cfg = AzureConfig::entra("myaccount", AzureIdentity::managed_identity(), "uploads");
```

Una *SAS* (firma de acceso compartido) es un texto firmado que da ciertos
permisos (leer, escribir, listar) hasta una fecha. Como un pase de un día en vez
de la llave de casa. `AzureConfig::sas` firma cada llamada con una:

```rust
// The token from the portal's "Shared access signature" page, with or without `?`.
let sas = std::env::var("AZURE_STORAGE_SAS")?;
let cfg = AzureConfig::sas("https://myaccount.blob.core.windows.net", sas, "uploads");
```

- La URL debe empezar por `https://`: el token va en cada URL de petición.
  `AzureBlobStorage::new` rechaza cualquier otra, y también una SAS junto con
  una identidad o credencial.
- `Debug` muestra `<redacted>` en lugar del token, y ningún texto de error
  contiene una URL de petición.
- `presigned_get_url` y `presigned_put_url` devuelven `None`: una URL prefirmada
  daría toda tu SAS al navegador. Usa una clave de cuenta o una identidad para
  subidas directas.
- Cuando la SAS caduca, las llamadas fallan con `403`. Pon una nueva y vuelve a
  crear el almacenamiento.

### Iniciar sesión en Azure: `AzureCredential`

Un *token de acceso* es una contraseña de corta vida que Azure da a tu app. Tu
app lo muestra a un servicio de Azure (Blob Storage, Key Vault) en cada
llamada. `AzureCredential` (feature `azure-identity`, que `storage-azure`
activa) obtiene estos tokens por ti y los guarda hasta poco antes de que
terminen. Piensa en un llavero: un llavero, una llave por puerta.

```rust
use rustango::azure::{AzureCredential, AzureIdentity};

// On AKS this is workload identity; anywhere else, the managed identity.
let cred = AzureCredential::new(AzureIdentity::from_env()?)?;

// A *scope* names the service the token is for.
let token = cred.token("https://vault.azure.net/.default").await?;
let header = format!("Bearer {}", token.secret());

// Storage can use the same credential, so both share its tokens.
let cfg = AzureConfig::with_credential("myaccount", cred.clone(), "uploads");
```

Quién inicia sesión (`AzureIdentity`):

| Identidad | Cuándo |
|---|---|
| `managed_identity()`, `user_assigned(client_id)` | App Service, una VM, Container Apps. La plataforma da una identidad a la app; no hay secreto que guardar. `managed_identity()` es la asignada por el sistema. |
| `workload_identity(tenant_id, client_id, file)` | AKS. `workload_identity_from_env()` lee `AZURE_TENANT_ID`, `AZURE_CLIENT_ID` y `AZURE_FEDERATED_TOKEN_FILE`. |
| `client_secret(tenant_id, client_id, secret)` | Un registro de app con secreto, para un servidor fuera de Azure. |

`AzureIdentity::from_env()` elige la identidad de carga de trabajo cuando
`AZURE_FEDERATED_TOKEN_FILE` está definida, y la identidad administrada cuando no.

Cómo se comporta:

- Un token por scope. Los clones los comparten. Diez llamadas que necesitan un
  token nuevo a la vez envían una sola petición y comparten la respuesta,
  también un error.
- Un token se renueva 300 segundos antes de terminar, o tras nueve décimas de
  su vida si eso llega antes. Si la renovación falla, se usa el token viejo
  hasta que termine de verdad.
- Cuando un servicio responde 401, llama a `cred.refused(scope, &token).await`.
  El siguiente `token()` obtiene uno nuevo. Si otra llamada ya obtuvo un token
  más nuevo, se queda ese.
- Tiene su propio cliente HTTP: sin redirecciones, como mucho 30 segundos por
  petición. Una identidad administrada nunca pasa por un proxy: su token llega
  por HTTP simple desde la máquina local, y un proxy podría leerlo.
- `Debug` nunca muestra un token ni un secreto. Solo `token.secret()` lo lee.

Opciones:

| Opción | Qué hace |
|---|---|
| `.token_url(url)` | Pide los tokens a esta URL: una nube soberana, o un servidor falso en tests. |
| `.with_http(client)` (trait `rustango::http::reqwest::WithHttp`) | Tu propio cliente `reqwest`, para un certificado raíz privado. Desactiva las redirecciones, y el proxy también con una identidad administrada. |
| `AZURE_AUTHORITY_HOST` | El host de inicio de sesión de otra nube, como `https://login.microsoftonline.us`. |
| `IDENTITY_ENDPOINT`, `IDENTITY_HEADER` | Los define App Service; se leen solos. |

Errores (`AzureAuthError`). Ninguno contiene un secreto, un token ni el cuerpo
de la respuesta:

| Error | Significado |
|---|---|
| `NotConfigured(why)` | Falta un ajuste o está mal: una variable sin definir, un id de tenant que no es un GUID ni un dominio, un archivo de token ilegible, un scope vacío o una URL de inicio de sesión sin `https` (un secreto de cliente o la identidad de carga de trabajo envían allí un secreto). |
| `Rejected { status, code }` | El servicio de tokens dijo que no, por ejemplo `400` con `code: Some("invalid_client")`. Revisa la identidad y sus permisos. |
| `Unavailable(why)` | No se pudo llegar al servicio de tokens, estaba ocupado (429 o 5xx) o no envió un token. Inténtalo más tarde. |

Diferencias con S3 que una subida directa debe respetar:

- El navegador debe enviar cada cabecera de `storage.presigned_put_headers(&put)`,
  que añade `x-ms-blob-type: BlockBlob`. La regla CORS de la cuenta debe
  permitirla junto con `Content-Type` e `If-None-Match`.
- Una SAS no puede firmar cabeceras, así que la URL no impone tamaño ni tipo.
  Confirma la subida con `metadata`. `MediaManager::begin_upload` rechaza un
  disco Azure; sube a través del servidor con `save_bytes`. Un PUT de solo
  creación recibe `c` sin `w`, así que la URL sigue sin poder sustituir un blob.
- Un solo PUT admite hasta 5000 MiB; por encima, `save_stream` prepara bloques.

---

## Archivos grandes: transmítelos en streaming

`save` y `load` reciben y devuelven buffers completos. Para un objeto grande, o
para mantener el bucket privado y pasar las subidas por tu servidor, usa
`save_stream` y `load_stream`: los fragmentos pasan según llegan, así que la
memoria se mantiene plana. Un `ByteStream` sale de un `Body` de axum, `Bytes` o un `Vec<u8>`
(`ByteStream::from`), o de cualquier stream de `Result<Bytes, StorageError>`
(`ByteStream::new`).

```rust
use axum::{body::Body, extract::{Path, State}, http::{header, HeaderMap, StatusCode}};
use rustango::storage::{BoxedStorage, ByteStream, PutConditions, StorageError};

// PUT /files: proxy the request body into storage.
async fn upload(State(storage): State<BoxedStorage>, headers: HeaderMap, body: Body)
    -> Result<String, StatusCode>
{
    let len = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .ok_or(StatusCode::LENGTH_REQUIRED)?;
    let key = format!("uploads/{}", uuid::Uuid::new_v4());
    let put = PutConditions::new().create_only();
    storage
        .save_stream(&key, len, ByteStream::from(body), &put)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(key)
}

// GET /files/{*key}: stream it back.
async fn download(State(storage): State<BoxedStorage>, Path(key): Path<String>)
    -> Result<Body, StatusCode>
{
    let stream = storage.load_stream(&key).await.map_err(|e| match e {
        StorageError::NotFound(_) => StatusCode::NOT_FOUND,
        _ => StatusCode::BAD_GATEWAY,
    })?;
    Ok(Body::from_stream(stream))
}
```

`save_stream` escribe exactamente `len` bytes. Un cuerpo de otro tamaño, o un
`put.content_length` distinto de `len`, se rechaza, y `create_only` rechaza una
clave existente. Un cuerpo que falla o se descarta no deja nada atrás. Una capa
de límite de cuerpo en la ruta debe permitir el tamaño que aceptas.

| Backend | Cómo hace streaming |
|---------|----------------|
| `LocalStorage` | archivo temporal en el directorio de destino, fsync y luego rename; `create_only` usa enlaces, así que nunca sustituye un archivo |
| `S3Storage` | un PUT de hasta 5 GiB; por encima, una subida multipart de hasta 10.000 partes (5 TiB), con una parte en vuelo. Por https el cuerpo se envía como `UNSIGNED-PAYLOAD`; por http plano (MinIO local, SeaweedFS) se firma cada fragmento de 64 KiB. `create_only` envía `If-None-Match: *` (en el Complete para multipart), que respetan AWS, MinIO y SeaweedFS |
| `AzureBlobStorage` | un Put Blob de hasta 5000 MiB; por encima, Put Block por cada parte y luego un Put Block List. `create_only` envía `If-None-Match: *` (en la lista) |
| `InMemoryStorage` | junta el cuerpo en memoria; `create_only` se comprueba bajo su cerrojo |
| otros | el default del trait: reúne el cuerpo en memoria y luego llama a `save`; rechaza `create_only` |

Una subida multipart fallida o descartada se aborta, y Azure nunca muestra
bloques sin confirmar, así que nunca se ve un objeto parcial. Un servidor que
conserva partes tras una caída debería tener igualmente una regla de ciclo de
vida que elimine las subidas multipart incompletas. `create_only` de
`LocalStorage` necesita enlaces duros; en FAT, SMB o algunos montajes FUSE
falla con un error que lo indica.

---

## Varios discos desde la configuración

Una app puede mezclar backends — dos buckets S3, un contenedor Azure, una caché
local — como discos con nombre. Decláralos en `[storage]` y construye un
`StorageRegistry`:

```toml
[storage]
default = "uploads"

[storage.disks.uploads]
driver          = "azure"
account         = "myaccount"
container       = "uploads"
public_endpoint = "https://files.example.com"   # optional: links browsers follow

[storage.disks.archive]
driver = "s3"
bucket = "archive"
region = "eu-west-1"
cdn    = "https://cdn.example.com/archive"

[storage.disks.cache]
driver = "local"
root   = "./var/cache"
```

```rust
let registry = StorageRegistry::from_settings(&settings.storage)?;
let uploads = registry.default_disk().expect("default disk");
```

Las claves quedan fuera del archivo: `RUSTANGO__STORAGE__DISKS__UPLOADS__ACCOUNT_KEY`,
`RUSTANGO__STORAGE__DISKS__ARCHIVE__SECRET_ACCESS_KEY`. Los nombres de disco van en
minúsculas `[a-z0-9_]` para que estas sustituciones lleguen a ellos. Un driver cuya
feature no está compilada es un error que nombra el disco, no un disco que falta en
silencio. `public_endpoint` hace que las URLs prefirmadas y `url()` apunten a la
dirección a la que llegan los navegadores, mientras que las lecturas y escrituras
siguen usando `endpoint`.

### Claves de un disco

`driver` decide qué otras claves cuentan. Una clave que un driver no usa se ignora.

| Clave | Driver | Qué hace |
|---|---|---|
| `driver` | todos | `local`, `s3` o `azure` |
| `cdn` | todos | URL base que `StorageRegistry::cdn_url` antepone a una clave |
| `root` | local | Carpeta donde viven los archivos. Obligatoria |
| `base_url` | local | Prefijo público de URL, de modo que la clave `k` recibe el enlace `{base_url}/k` |
| `bucket` | s3 | Nombre del bucket. Obligatorio |
| `region` | s3 | Por defecto `us-east-1` |
| `access_key_id` | s3 | El id de la clave de acceso |
| `secret_access_key` | s3 | El secreto. Defínelo con una variable de entorno, no en el archivo |
| `path_style` | s3 | `true` pone el bucket en la ruta (`https://host/bucket/key`) en vez de en el host. MinIO y R2 lo piden. Por defecto `false` |
| `endpoint` | s3, azure | Un servidor no estándar: MinIO, R2, Azurite |
| `public_endpoint` | s3, azure | La dirección que alcanzan los navegadores, cuando no es `endpoint` |
| `account`, `account_key`, `container` | azure | Cuenta de almacenamiento, su clave en base64 (por variable de entorno, por favor) y el contenedor de blobs |

Un disco MinIO, con el secreto fuera del archivo:

```toml
[storage.disks.media]
driver            = "s3"
bucket            = "media"
endpoint          = "http://localhost:9000"
path_style        = true
access_key_id     = "minioadmin"
# RUSTANGO__STORAGE__DISKS__MEDIA__SECRET_ACCESS_KEY=...
```

---

## La biblioteca de medios

Cuando los archivos son registros de primera clase — rastreados en la base de datos, navegables en
el admin, con entrega por CDN/prefirmada — recurre a `rustango::media` en lugar de a
`Storage` en bruto. `MediaManager` persiste una fila `Media` por archivo y
admite dos flujos de subida:

- **Del lado del servidor:** `manager.save_bytes(...)` almacena los bytes y la fila en una sola
  llamada.
- **Directo al almacenamiento:** `manager.begin_upload(...)` devuelve una URL de **PUT
  prefirmado** a la que el navegador sube directamente (tu servidor nunca hace de proxy de los
  bytes), luego confirmas la fila. El PUT debe enviar cada cabecera de
  `ticket.headers` (`Content-Type`, `If-None-Match: *` y `x-ms-blob-type` en
  Azure), así que la regla CORS del bucket debe permitirlas. La URL puede crear el
  objeto una vez y nunca sustituirlo. Concede también `s3:ListBucket`: sin él, S3
  responde a un objeto que falta con 403, y finalize devuelve 502 en lugar de
  marcar la fila como `Failed`.

```rust
use rustango::media::{Media, MediaManager};

let manager = MediaManager::new(pool.clone(), registry);
// Hand the browser a short-lived download link:
// Devuelve Option<String> — None en backends que no pueden firmar (p. ej. disco local).
let Some(url) = manager.presigned_get(&media, Duration::from_secs(3600)).await else {
    return Err(/* sin URL firmada para este backend */);
};
```

También gestiona el borrado lógico y la purga de huérfanos. El flujo completo se somete a prueba
en `media_sqlite_live.rs`; los métodos prefirmados y de subida directa del manager
funcionan en los tres backends.

### Servir medios en una página pública

Una página pública **no** pasa por `media::router`. Ese router es la API de
gestión interna — subidas, borrados, etiquetas, navegación — y responde `401`
a quien no haya iniciado sesión, en todas sus rutas, por diseño.

Resuelve la URL desde tu propio handler:

```rust
// tu propia ruta pública
let url = manager.public_url(media_id).await?;   // Option<String>, sin firma
```

`public_url` es una consulta a la base de datos más una cadena; no firma nada
ni espera a un firmante, y por eso encaja en una página. Dos modelos de
entrega, y elegir entre ellos es la decisión real:

| | bucket público / CDN | bucket privado + presignado |
|---|---|---|
| dirección | `manager.public_url(id)` — estable | `manager.presigned_get(&m, ttl)` — caduca |
| cacheable | sí, por navegadores y CDN | no; el router envía `no-store` |
| quién puede descargar | cualquiera con la URL | cualquiera con la URL, hasta que caduque |
| para qué | páginas públicas, `<img src>` | el router de gestión, herramientas internas |

`public_url` te dice **dónde** se serviría el objeto; no lo hace legible.
Apúntalo a un bucket privado y obtendrás una URL correcta y un 403 — ese caso
quiere una URL presignada, que deliberadamente no es cacheable ni compartible.

Para archivos en disco local en lugar de un bucket, el handler de estáticos ya
hace esto y no necesita ninguna fila de medios:

```rust
Cli::new().with_uploads("/uploads", "./var/uploads")
```

**Si estabas a punto de escribir un authorizer `AllowAll` para que funcione
una página pública, para.** Eso abre las 16 rutas — incluidas `DELETE` y el
`PUT` presignado — a todo el mundo, que es justo el agujero que cerró 0.57.7.

### El router de gestión necesita una política de autorización

`media::router` monta 16 rutas JSON sobre el manager, todas ellas acciones de
gestión sobre la biblioteca. **Todas están protegidas y no hay un valor por
defecto permisivo.** Constrúyelo con `media_router_with` y pasa una política:

```rust
use rustango::media::router::{media_router_with, MediaPerms};

let app = axum::Router::new()
    .nest("/media", media_router_with(manager, MediaPerms::new(pool)));
```

No existe un router sin política. Antes de 0.57.7, esas rutas no tomaban ningún extractor de autenticación,
autorización ni tenant, así que `GET /media/{id}` devolvía la fila **y una
URL de descarga prefirmada de S3** a cualquiera capaz de adivinar un entero,
y `POST /uploads/begin` emitía un `PUT` prefirmado para un prefijo de clave
elegido por quien llamaba.

`MediaPerms` (necesita la feature `tenancy`) comprueba los codenames de
permiso `{tabla}.{acción}` que el admin ya usa — `rustango_media.view` para
leer, `rustango_media_collections.add` para crear una carpeta, etc. Móntalo
**dentro** de `require_auth`, que es lo que inyecta la identidad que lee; sin
eso toda petición es un `401`. Los superusuarios se saltan la comprobación de
codenames — pero **no** `allow_disks`, que también les obliga: `is_superuser`
eleva dentro de un tenant, y el almacén de objetos se comparte entre todos.
Solo un superusuario puede fijar el `uploaded_by_id` de otro usuario, y archivar
en una colección (subida, movimiento o una colección anidada) también necesita
`rustango_media_collections.view`.

Tres cosas que no hace:

- **Decisiones a nivel de fila.** Un `rustango_media.view` lee *cualquier*
  fila de medios por id. `MediaManager` tiene un único pool, así que un
  despliegue multi-tenant acota las filas por su cuenta — para eso
  implementas `MediaAuthorizer`. `MediaTarget` nombra la fila (`Media(id)`,
  `Collection(id)`, `CollectionSubtree(id)`, …) precisamente para que se pueda
  escribir una política por fila. `?recursive` sobre el contenido de una colección
  llega como `CollectionContents { id, recursive: true }` — el mismo destino,
  marcado — para que una política pueda ser más estricta con la lectura amplia sin
  perder la colección que nombra.
- **Acotar el almacén de objetos.** `disk` lo suministra quien llama en
  `POST /uploads/begin` y el `StorageRegistry` es de todo el proceso, así que
  un pool por inquilino aísla la base de datos y no el bucket: un
  `rustango_media.add` a secas escribe en cualquier disco que el proceso
  conozca. Indica cuáles con
  `MediaPerms::new(pool).allow_disks(["user-uploads"])`. Los prefijos dentro de
  un disco siguen necesitando `MediaAuthorizer`, que recibe `key_prefix`.
- **Adivinar qué significa una ruta nueva.** `MediaAction` y `MediaTarget`
  son `#[non_exhaustive]`: termina una política propia en `_ => false` y una
  ruta añadida más adelante llegará denegada en lugar de permitida.

Conviene saberlo al escribir la tuya: `DELETE /collections/{id}` borra el
**subárbol** completo y reasigna los medios de cada nivel, así que llega como
`Delete(CollectionSubtree(id))` y no como `Delete(Collection(id))` — y bajo
`MediaPerms` necesita `rustango_media.change` además de
`rustango_media_collections.delete`, porque escribe en la tabla de medios.
[UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md)
tiene las notas de migración.

### Cómo se crean las tablas de medios

Las tablas de medios (`rustango_media`, `rustango_media_collections`,
`rustango_media_tags`, `rustango_media_tag_links`) son modelos gestionados. Su
esquema se envía como una **migración de sistema** y se crea — por inquilino, cuando la
característica `media` está activada — de la misma forma que el resto de las propias tablas del
framework, cada vez que ejecutas `migrate` / aprovisionas un inquilino. No hay un paso perezoso de
«crear en el primer uso»; si la característica está desactivada, las tablas nunca se crean.

---

## Archivos estáticos: nombres con hash, SRI e imágenes en un solo archivo

Tus propios CSS, JS y WASM no son subidas; sírvelos con
`http::static_files::StaticFiles`. Las apps sin `admin` activan solo la feature
`static-files` (y `security-headers`, `test-client` según haga falta).

`AssetManifest` da a cada archivo un nombre con hash del contenido y un hash de
Subresource Integrity. Móntalo junto con los archivos para que los nombres con
hash se sirvan como `immutable` durante un año, y enlázalos desde las
plantillas:

```rust
use rustango::http::static_files::{static_router, AssetManifest, StaticFiles};

let manifest = AssetManifest::from_dir("static")?.prefix("/static");
let app = Router::new()
    .nest("/static", static_router(StaticFiles::new("static").manifest(manifest.clone())));
// asset_url(name=...) y asset_integrity(name=...); regístralo antes de cargar las plantillas.
let mut tera = rustango::templates::extensions::html_tera();
manifest.register_tera(&mut tera);
rustango::templates::extensions::load_glob(&mut tera, "templates/**/*")?;
```

```html
<script src="{{ asset_url(name='js/app.js') }}"
        integrity="{{ asset_integrity(name='js/app.js') }}" crossorigin="anonymous"></script>
```

El manifiesto se construye a partir de los archivos tal como están al arrancar,
así que nunca queda obsoleto; `to_json()` lo escribe para un bundler. Para
distribuir un solo binario sin carpeta `static/`, compila el directorio dentro:

```rust
use rustango::http::static_files::{AssetManifest, EmbeddedDir, StaticFiles};

static ASSETS: EmbeddedDir = rustango::embed_static!("static");
let manifest = AssetManifest::from_embedded(&ASSETS).prefix("/static");
let files = StaticFiles::embedded(ASSETS).manifest(manifest);
```

`embed_static!` omite los nombres que empiezan por `.`. Las ediciones
recompilan el crate; un archivo nuevo necesita
`println!("cargo:rerun-if-changed=static");` en `build.rs`.


---

## Referencia

**Trait `Storage`:** `save(key, &bytes)` · `load(key)` · `delete(key)` ·
`exists(key)` · `url(key) -> Option<String>`, más los métodos con default `save_with_content_type`,
`presigned_get_url(key, ttl)`, `presigned_put_url(key, ttl, &put)`, `presigned_put_headers(&put)`, `metadata(key)`,
`save_stream(key, len, body, &put)` y `load_stream(key)`
(un backend que firma sobrescribe el par presign; los defaults devuelven `None`).

**`UploadConfig`:** `new(prefix)` · `.max_bytes(n)` · `.max_files(n)` · `.allowed_extensions(&[..])`
(insensible a mayúsculas/minúsculas) · `.randomize_filename(bool)`. Usado por
`save_uploads(multipart, &cfg, &storage)`.

**Backends:** `LocalStorage` (disco) · `S3Storage` (almacenamiento de objetos, `storage-s3`) · `AzureBlobStorage` (`storage-azure`)
· `InMemoryStorage` (pruebas). Todos devuelven un `BoxedStorage`.

---

## Véase también

- [El admin](admin.md) — los medios y los widgets de FK muestran los archivos subidos en la UI.
- [Trabajos en segundo plano](jobs.md) — redimensiona/transcodifica una subida fuera de la petición.
- [Caché](caching.md) — el mismo patrón de trait «cambia-el-backend».
- [Guía de seguridad](security.md) — validar entradas de subida no confiables.
- [Tareas comunes](common-tasks.md) — respuestas cortas que enlazan a ejemplos completos.
