# Firma de solicitudes con HMAC

La firma HMAC demuestra **tanto quién envió una solicitud como que no fue
alterada en tránsito**. El cliente firma cada solicitud con un secreto
compartido; el servidor recalcula la firma y las compara. A diferencia de una
[clave de API](auth-api-keys.md) de tipo bearer — que es reproducible si se
captura — una firma HMAC cubre el método, el host, la ruta, la query, la marca temporal
y el cuerpo, de modo que una solicitud manipulada o caducada se rechaza. Es el
esquema que usan AWS SigV4 y las firmas de webhooks, y **Rustango** lo incluye
como una única capa tower.

[![Firma HMAC en Rustango: el cliente firma method+path+query+date+body-hash con un secreto compartido; HmacAuthLayer recalcula y compara en tiempo constante, rechazando solicitudes manipuladas o caducadas](../img/auth-hmac.png)](../img/auth-hmac.png)

> **¿Nuevo en algún término de aquí?** *HMAC*, *secreto compartido*, *replay*,
> *comparación en tiempo constante* — consulta el [glosario](glossary.md).

> **Fuente:** `rustango::auth::hmac_auth` (`HmacAuthLayer`, `KeyResolver`,
> `KeyTenantResolver`, `RequestToSign`, `sign_now`, `sign_request`) — detrás de la feature `hmac-auth` (en `batteries`, no en el conjunto por defecto; la
> protección contra replay además necesita `cache`, y `bind_tenants` /
> `KeyTenantResolver` necesitan `tenancy`).
>
> **Versión ejecutable:** cada fragmento está copiado de
> [`auth_hmac_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_hmac_doc.rs)
> (`cargo test -p rustango --test auth_hmac_doc`).

## Tabla de contenidos

- [Cuándo usarlo](#cuándo-usarlo)
- [Qué se firma](#qué-se-firma)
- [Servidor: verificar con la capa](#servidor-verificar-con-la-capa)
- [Cliente: firmar una solicitud](#cliente-firmar-una-solicitud)
- [Apps multi-tenant](#apps-multi-tenant)
- [Desfase de reloj y replay](#desfase-de-reloj-y-replay)
- [Límites](#límites)
- [Véase también](#véase-también)

---

## Cuándo usarlo

| Usa… | Cuándo |
|---|---|
| [Clave de API](auth-api-keys.md) (Bearer) | Autenticación de máquina sencilla; el riesgo de captura es aceptable (TLS, rotación corta). |
| **Firma HMAC** | Necesitas **integridad por solicitud + resistencia a replay** — webhooks, APIs de socios, cualquier cosa donde una solicitud capturada no deba ser reutilizable ni modificable. |
| [JWT](auth-jwt.md) | Tokens de usuario sin estado y autodescriptivos con claims. |

HMAC requiere que ambos lados tengan el mismo secreto fuera de banda (tú lo
aprovisionas), y relojes razonablemente sincronizados.

---

## Qué se firma

El cliente construye una cadena canónica y le aplica HMAC-SHA256 con el secreto
compartido:

```text
<UPPERCASE-METHOD>\n
<LOWERCASE-HOST>\n
<PATH>\n
<SORTED-QUERY>\n
<X-DATE>\n
<HEX-SHA256(BODY)>
```

Dos cabeceras de la solicitud llevan el resultado:

- `X-Date` — una marca temporal RFC 3339 (también parte de la cadena firmada).
- `Authorization: HMAC-SHA256 keyId=<id>,signature=<base64>`

Como la query se **ordena** en ambos extremos, `?b=2&a=1` y `?a=1&b=2` producen
la misma firma. Como el cuerpo se hashea dentro de la cadena, cambiar un solo
byte la invalida.

El host es la cabecera `Host` (o la autoridad HTTP/2) sin su puerto, en
minúsculas. Una solicitud cuyo `Host` y autoridad nombran hosts distintos es un
`401`. Sin fijarlo, la capa confía en el
`Host` de la propia solicitud: una solicitud reenviada a otro servicio que comparte
la clave, con un `Host` que aún nombra al primero, pasa. Si varios servicios
comparten una clave, fije cada uno con `.host("api.example.com")` o póngalo detrás
de un proxy que imponga `Host`. Fíjelo también detrás de un proxy que reescribe
`Host`.

---

## Servidor: verificar con la capa

`HmacAuthLayer::new` recibe un **`KeyResolver`** — un closure que mapea un
`keyId` a su secreto (`None` ⇒ clave desconocida ⇒ 401). Adjúntalo como una
capa tower normal delante de las rutas que quieras proteger:

```rust
use std::sync::Arc;
use rustango::auth::hmac_auth::{HmacAuthLayer, KeyResolver};
use tower::Layer;

// Resolve key ids to secrets — back this with your DB / secret store.
let resolver: KeyResolver = Arc::new(|key_id: &str| {
    (key_id == "k_demo").then(|| b"shared-secret-at-least-32-bytes-long!!".to_vec())
});

let layer = HmacAuthLayer::new(resolver)
    .tolerance_secs(300);                 // ±5 min clock-skew window (default)

let app = protected_router.layer(layer);
```

Una solicitud firmada correctamente pasa; manipula el cuerpo, quita `X-Date`, o
firma con una clave desconocida y será un `401`:

```rust
// correctly signed            → 200
// body changed after signing  → 401  (signature mismatch)
// missing X-Date header       → 401
// keyId the resolver rejects  → 401
```

> **Qué clave firmó.** Tras una firma válida, la capa deja un `auth::ApiKeyId`
> (`hmac:<keyId>`, nunca el secreto) en las extensiones de la solicitud; léelo
> para líneas de auditoría o un límite por clave (ver
> [claves de API](auth-api-keys.md#autenticar-peticiones)). No hay extractor de
> usuario: HMAC prueba el mensaje, no una sesión. Los rechazos son respuestas de error JSON, no un error tipado sobre el
> que hagas match: `401` para una firma, fecha o clave incorrecta o ausente,
> `413` para un cuerpo por encima del límite y, con `bind_tenants`, `403` para el
> tenant equivocado (`503` cuando falla la búsqueda del tenant).

---

## Cliente: firmar una solicitud

`sign_now` firma con la hora actual y devuelve los dos valores de cabecera para
adjuntar (`sign_request` es la variante que toma una fecha RFC 3339 explícita):

```rust
use rustango::auth::hmac_auth::sign_now;

let body = br#"{"amount": 100}"#;
let (x_date, authorization) =
    sign_now("k_demo", b"shared-secret-at-least-32-bytes-long!!",
             "POST", "api.example.com", "/api/charge", "", body);

// Attach both headers and send the EXACT body you signed:
let req = http::Request::post("/api/charge")
    .header("x-date", x_date)
    .header("authorization", authorization)
    .body(body.to_vec())?;
```

La firma es base64; el hash del cuerpo dentro de la cadena canónica es hex. Envía
el cuerpo byte por byte tal como lo firmaste — cualquier proxy que lo reescriba
(recompresión, reserialización de JSON) rompe la verificación.

---

## Apps multi-tenant

La cabecera de tenant y el puerto no se firman por defecto, y la capa no conoce
ningún tenant. En una app que resuelve tenants:

- `.bind_tenants(tenant_of)` asigna a cada id de clave el tenant (`TenantSlug`: slug e id de org) por el
  que puede actuar (un `KeyTenantResolver`; `None` significa que la clave puede
  actuar para cualquier tenant). La capa resuelve el tenant de la solicitud con
  el contexto de tenant montado y responde `403` cuando no coincide, o cuando no
  hay ninguno. Esto se ejecuta después de comprobar la firma.
- `.signed_headers(["x-org"])` añade cabeceras a la cadena firmada, y
  `.sign_port()` añade el puerto de `Host`. Cada una añade una línea
  `name:value`, ordenadas por nombre. El cliente firma la misma lista con
  `RequestToSign::header` y `port`; una cabecera que la solicitud omite se firma
  como vacía.

---

## Desfase de reloj y replay

La marca temporal `X-Date` acota el replay: una solicitud cuya fecha esté fuera
de `tolerance_secs` (por defecto ±300 s) se rechaza, de modo que una solicitud
capturada solo es reutilizable dentro de esa ventana corta. Para cerrarla por
completo, adjunta un **almacén de nonce** (cualquier `cache::Cache`) y cada firma
podrá gastarse una sola vez. Una firma verificada se guarda el doble de
`tolerance_secs`, y una repetición recibe un `401`:

```rust
use rustango::cache::InMemoryCache;

let layer = HmacAuthLayer::new(resolver)
    .tolerance_secs(120)
    .nonce_store(Arc::new(InMemoryCache::new()));  // reject replays
```

Sin `.nonce_store`, la capa usa la caché compartida de la app
(`cache::configure_shared`, o `[cache] backend = "redis"` con la `Cli`) si la
hay. En producción usa un almacén **compartido** (Redis) para que la protección
se mantenga a través de las réplicas — una caché en proceso solo protege una
instancia, y el arranque lo avisa. Un `NullCache` no guarda nada, así que el
arranque avisa de que nunca cuenta. La comprobación de replay falla en modo
abierto (fail-open) ante un error de caché (disponibilidad por encima del
estrecho riesgo dentro de la ventana) y registra un aviso para esa solicitud;
`.on_store_error(OnStoreError::Deny)` responde `503` en su lugar.

---

## Límites

- **±desfase simétrico, fechas RFC 3339.** Ambos relojes deben estar más o menos
  sincronizados; el cliente debe enviar la misma marca temporal que firmó
  (`sign_now` te la devuelve).
- **Almacenamiento completo del cuerpo en búfer.** El cuerpo se lee en memoria
  para hashearlo (límite por defecto 10 MiB → `413`; súbelo con `.body_limit(n)`
  pero cuida la memoria). Los cuerpos en streaming no están soportados.
- **La firma va en base64 en el cable, el hash del cuerpo va en hex** — fácil de
  confundir al escribir un cliente en otro lenguaje.
- **Mantén la capa lo más externa posible** respecto a cualquier cosa que mute
  el cuerpo.

---

## Véase también

- [Claves de API](auth-api-keys.md) — credencial bearer más sencilla cuando la
  integridad/replay no son una preocupación.
- [Backends de autenticación](auth-backends.md) — para identificar a un *usuario*
  por solicitud (HMAC demuestra la integridad del mensaje, no una identidad de
  sesión).
- [Webhooks](security.md) — la contraparte entrante: verificar firmas en los
  eventos que recibes.
- [Middleware](middleware.md) — cómo se adjuntan y ordenan las capas tower.
