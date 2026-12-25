# WebSockets y SSE

La mayoría de las peticiones son de un solo disparo: pregunta, respuesta, listo. Las
características **en tiempo real** son la excepción — una notificación en vivo, una barra de
progreso, un panel que se actualiza solo, un chat. El servidor necesita *empujar* al navegador sin
que se lo pidan. **Rustango** te ofrece ambos transportes de push sobre una sola base:

- **SSE (Server-Sent Events)** — un flujo unidireccional, servidor → navegador, sobre HTTP
  simple. El `EventSource` integrado del navegador se reconecta automáticamente. Lo más simple que
  funciona; úsalo para notificaciones, progreso, contadores en vivo, feeds.
- **WebSockets** — un canal full-duplex, en ambas direcciones. Úsalo cuando el
  cliente también envía (chat, edición colaborativa, presencia).

Ambos se difunden a través del mismo **bus de difusión** en proceso ([`EventBus`]), de modo que
«envía esto a cada cliente conectado» es una sola llamada independientemente del transporte.

> **Fuente:** `rustango::http::sse` (`EventBus`) — tras la característica **`sse`**; y
> `rustango::http::ws` (`WsHub`, `WsConfig`, `ws_handler`) — tras la
> característica **`websocket`** (implica `sse` + `axum/ws`). Ambas están en `batteries`,
> no en el conjunto de características por defecto. El canal servidor→cliente del servidor MCP
> (`rustango::mcp::transport`) es un consumidor de producción del lado SSE.
>
> **Referencia ejecutable:** los snippets autorizados y actualizados son las
> guías de inicio rápido de los módulos en `src/http/sse.rs` y `src/http/ws.rs`; la difusión del
> `EventBus` está cubierta por los tests unitarios en `src/http/sse.rs`.

> **¿Nuevo con algún término aquí?** *SSE*, *WebSocket*, *broadcast*, *keep-alive/ping*,
> *back-pressure* — ver el [glosario](glossary.md).

## Tabla de contenidos

- [¿SSE o WebSocket — cuál?](#sse-o-websocket--cuál)
- [El bus de difusión](#el-bus-de-difusión)
- [Server-Sent Events](#server-sent-events)
- [WebSockets](#websockets)
- [Enviar desde otro sitio](#enviar-desde-otro-sitio)
- [Eventos por usuario](#eventos-por-usuario)
- [Entre procesos](#entre-procesos)
- [Auth y multi-inquilino](#auth-y-multi-inquilino)
- [Notas de escalado](#notas-de-escalado)
- [Flags de características](#flags-de-características)

---

## ¿SSE o WebSocket — cuál?

| | **SSE** | **WebSocket** |
|---|---|---|
| Dirección | solo servidor → cliente | bidireccional |
| Transporte | HTTP simple (`text/event-stream`) | upgrade `ws://` / `wss://` |
| Reconexión | automática (integrada en `EventSource`) | la gestionas tú (o lo hace una biblioteca cliente) |
| Proxies / infra | solo HTTP — trivialmente proxeable | necesita proxies conscientes del upgrade |
| API del cliente | `new EventSource(url)` | `new WebSocket(url)` |
| Úsalo para | notificaciones, progreso, contadores en vivo, feeds | chat, presencia, edición colaborativa, cualquier cosa que el cliente también *envíe* |

**Regla general:** si el cliente solo *recibe*, usa SSE — es menos código, se reconecta automáticamente y viaja sobre HTTP ordinario. Recurre a un WebSocket solo cuando el cliente también *envía*.

## El bus de difusión

Ambos transportes se apoyan en [`EventBus<T>`] — un canal de difusión barato de clonar. Un
solo `send` alcanza a cada suscriptor; los suscriptores lentos se rezagan en lugar de bloquear a
los demás. `T` es tu propio tipo de mensaje `Clone`.

```rust
use rustango::http::sse::EventBus;
use serde::{Serialize, Deserialize};

#[derive(Clone, Serialize, Deserialize)]
struct Notification { kind: String, message: String }

// capacity = per-subscriber buffer; older messages drop for a lagging client.
let bus: EventBus<Notification> = EventBus::new(100);

// share `bus` via router state (it's Clone). Then from anywhere:
let delivered = bus.send(Notification { kind: "info".into(), message: "Saved".into() });
//  `delivered` = how many connected clients received it (0 = no-op).
```

API de `EventBus`: `new(capacity)`, `send(event) -> usize`, `subscribe() ->
broadcast::Receiver<T>`, `receiver_count() -> usize`.

## Server-Sent Events

Cablea el bus a un endpoint SSE con la respuesta `Sse` de axum + un
`async_stream::stream!` que reenvía cada mensaje de difusión como un evento. Añade
`async-stream` y `futures` a tu `Cargo.toml`.

```rust
use std::convert::Infallible;
use axum::{extract::State, response::sse::{Event, KeepAlive, Sse}, routing::get, Router};
use futures::Stream;
use rustango::{server::shutdown::Shutdown, http::sse::EventBus};

async fn events(
    shutdown: Shutdown,
    State(bus): State<EventBus<Notification>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut rx = bus.subscribe();
    let stream = async_stream::stream! {
        loop {
            let msg = match rx.recv().await {
                Ok(msg) => msg,
                // A slow client skipped messages; keep it connected.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let json = serde_json::to_string(&msg).unwrap_or_default();
            yield Ok(Event::default().event("notification").data(json));
        }
    };
    // keep-alive comments stop idle connections being reaped by proxies.
    // Ends the stream when the server stops.
    Sse::new(shutdown.cut(stream)).keep_alive(KeepAlive::default())
}

let app = Router::new()
    .route("/events", get(events))
    .with_state(bus.clone());
```

Navegador — el `EventSource` integrado se conecta y se reconecta automáticamente:

```js
const es = new EventSource('/events');
es.addEventListener('notification', (e) => {
  const n = JSON.parse(e.data);
  console.log(n.kind, n.message);
});
es.onerror = () => {/* EventSource retries automatically */};
```

## WebSockets

Para tráfico bidireccional, usa [`WsHub`] + [`ws_handler`]. El hub envuelve un
`EventBus` y añade pings keep-alive, (de)serialización JSON y el manejo de consumidores
lentos; `ws_handler` ejecuta una conexión hasta que el cliente se desconecta.

```rust
use std::time::Duration;
use axum::{extract::{State, WebSocketUpgrade}, http::HeaderMap, response::Response, routing::get, Router};
use rustango::{server::shutdown::Shutdown, http::sse::EventBus, http::ws::WsHub};
use serde::{Serialize, Deserialize};

#[derive(Clone, Serialize, Deserialize)]
struct Tick { value: i64 }

let bus: EventBus<Tick> = EventBus::new(100);
let hub = WsHub::new(bus).keepalive(Duration::from_secs(20));

async fn ws_route(
    ws: WebSocketUpgrade,
    shutdown: Shutdown,
    headers: HeaderMap,
    State(hub): State<WsHub<Tick>>,
) -> Response {
    // Rechaza un `Origin` ajeno; limita el lector de tramas a `max_message_bytes`.
    hub.upgrade(ws, shutdown, &headers)
}

let app = Router::new()
    .route("/ws", get(ws_route))
    .with_state(hub.clone());

// From anywhere — one call fans out to every connected socket:
hub.broadcast(Tick { value: 42 });
```

```js
const ws = new WebSocket(`${location.origin.replace('http', 'ws')}/ws`);
ws.onmessage = (e) => { const t = JSON.parse(e.data); console.log('tick', t.value); };
```

**Ajuste** mediante [`WsConfig`] (métodos de builder en `WsHub`):

| Perilla | Por defecto | Efecto |
|---|---|---|
| `.keepalive(Duration)` | 30 s | intervalo de `Ping`, con o sin tráfico; un par que calla un intervalo entero tras un ping se cierra |
| `.on_message(fn(&str) -> Option<String>)` | ninguno | maneja texto cliente→servidor; devuelve `Some(reply)` para responder con eco **solo a ese cliente** (llama a `hub.broadcast(..)` para la difusión) |
| `.max_message_bytes(n)` | 1 MiB | cierra la conexión con el código 1009 (demasiado grande) si un mensaje del cliente excede esto |
| `.max_connections(n)` | ninguno | sockets abiertos como máximo; por encima `upgrade` responde 503 |
| `.trusted_origins([..])` | ninguno | orígenes, además del host propio de la petición, que pueden abrir un socket |

Cada socket abierto también ocupa una de las plazas `RUSTANGO_MAX_CONNECTIONS` del servidor hasta que se cierra.

**Los consumidores lentos** no se descartan en silencio: a un cliente rezagado se le indica que
se perdió `n` mensajes para que pueda resincronizarse o continuar: recibe el frame
de texto `{"_lagged": n}`. Los frames binarios del cliente se descartan. Para pasar
una `WsConfig` completa, constrúyela con `WsConfig::default().with_keepalive(..)` (también
`with_on_message`, `with_max_message_bytes`) y usa `WsHub::with_config(bus, config)`;
`hub.receiver_count()` cuenta los sockets abiertos.

Ambos toman [`Shutdown`] como extractor. Cuando el servidor se detiene, un flujo SSE envuelto en `shutdown.cut(..)` termina y un socket recibe Close 1001 (going away), así un despliegue no espera el plazo de drenaje.

## Enviar desde otro sitio

El bus/hub es `Clone` y vive en el state del router, de modo que cualquier parte de tu
aplicación — un handler de petición, un [trabajo en segundo plano](jobs.md), un receptor de
[señal](models.md) — puede empujar a cada cliente conectado sosteniendo un clon y llamando a
`bus.send(..)` / `hub.broadcast(..)`. Un patrón común: un trabajo termina → difunde una
notificación de «hecho» → el flujo SSE abierto del navegador actualiza la UI.

Un solo `EventBus` puede respaldar **tanto** una ruta SSE como una ruta WebSocket a la vez —
`WsHub::bus()` te entrega el bus subyacente para compartirlo con un handler SSE, de modo que los
clientes de cualquiera de los dos transportes ven el mismo flujo.

## Eventos por usuario

`KeyedEventBus<K, T>` da a cada clave, como el id de un usuario o de una cuenta,
su propio tema: `send(&key, event)` llega solo a los suscriptores de esa clave, y
un tema vive solo mientras alguien está suscrito. Una `Subscription` lee con
`recv()`:

```rust
use rustango::http::sse::{KeyedEventBus, Recv};

let bus: KeyedEventBus<i64, Notification> = KeyedEventBus::new(100);

// In the SSE handler, after auth:
let mut sub = bus.subscribe(user.id);
let stream = async_stream::stream! {
    while let Some(got) = sub.recv().await {
        let event = match got {
            Recv::Event(n) => Event::default().event("notification")
                .data(serde_json::to_string(&n).unwrap_or_default()),
            // Events were missed: tell the client to reload its state.
            Recv::Resync => Event::default().event("resync").data(""),
            _ => continue,
        };
        yield Ok::<_, Infallible>(event);
    }
};

// Anywhere else:
bus.send(&user.id, Notification { kind: "info".into(), message: "Saved".into() });
```

**Contrato de retraso.** `Recv::Resync` significa que se perdieron eventos: el
suscriptor se quedó más de `capacity` atrás o (en `PgEventBus`) la conexión a la
base de datos se cayó. No se reproduce nada, así que el cliente recarga lo que
muestra y sigue escuchando. `recv()` devuelve `None` cuando el bus ya no existe.

## Entre procesos

`PgEventBus<K, T>` (features `sse` + `postgres`) es el bus con claves sobre
`LISTEN`/`NOTIFY` de PostgreSQL, de modo que un worker en otro proceso puede
publicar:

```rust
use rustango::auth::signed_cookie::SessionSecret;
use rustango::http::sse::{EventChannel, EventScope, PgEventBus};

// In every process, on the same channel name and secret:
let secret = SessionSecret::require_from_env()?;
let channel =
    EventChannel::new(EventScope::global("shop"), "notifications", &secret).capacity(100);
let bus: PgEventBus<i64, Notification> = PgEventBus::connect_postgres(&pool, channel).await?;

let mut sub = bus.subscribe(user.id);            // web process
bus.publish(&user.id, &notification).await?;      // any process
```

- `K` y `T` viajan como JSON; un evento que supere el límite de 8000 bytes de
  PostgreSQL se rechaza (`BusError::TooLarge`). Envía un id y deja que el
  cliente obtenga el resto.
- Dentro de un bloque `atomic` sobre el mismo pool, `publish` sale en el commit
  y no sale en absoluto con un rollback.
- Una conexión perdida se reabre, y cada suscriptor recibe `Recv::Resync`.
- `LISTEN` y `NOTIFY` no requieren privilegios y abarcan toda la base de datos,
  así que el canal en el cable es un HMAC del nombre y del esquema del pool bajo
  `secret`. El SQL sin el secreto, como el rol de un inquilino por esquema, no
  puede escuchar ni inyectar, y un bus sobre un pool acotado a un esquema solo
  oye su propio esquema. Los inquilinos con su propia base de datos están
  aislados de todos modos.
- Cada bus mantiene una conexión de su pool para `LISTEN`: construye uno por
  proceso (es `Clone`), no uno por petición.

## Auth y multi-inquilino

Un navegador envía cookies en un handshake WebSocket de origen cruzado y la capa CSRF se salta un GET, así que `WsHub::upgrade` comprueba el `Origin` por sí mismo: debe ser el host propio de la petición o estar en `.trusted_origins(..)` (misma sintaxis que `csrf_trusted_origins`, incluido `https://*.example.com`); si no, `403`. Un cliente que no envía `Origin` (no es un navegador) pasa. Un `on_upgrade` escrito a mano no tiene esa comprobación: haz lo mismo allí.

Las rutas SSE/WS son rutas axum ordinarias — superpón tu auth habitual sobre ellas
(sesión, [JWT](auth-jwt-api.md), [clave de API](auth-api-keys.md)) exactamente como lo
harías con cualquier handler; añade el extractor a la ruta y rechaza antes de
suscribir. En una aplicación multi-inquilino, resuelve el inquilino en la conexión y usa un
**bus por inquilino** (o filtra los mensajes por inquilino) para que los eventos de un
inquilino nunca alcancen a los clientes de otro. El [servidor MCP](mcp.md) hace exactamente
esto — su canal SSE autenticado y por agente se construye sobre esta misma base `sse`.

## Notas de escalado

`EventBus` es un `tokio::sync::broadcast` **en proceso** — la difusión es instantánea
y ligera en bloqueos, pero solo alcanza a los clientes conectados a *este* proceso. ¿Ejecutas
varias instancias de la aplicación detrás de un balanceador de carga? Un cliente conectado al nodo A
no verá un evento enviado en el nodo B. Para difundir entre nodos, tiende un puente entre el bus y
un pub/sub externo (p. ej. Redis) — publica ahí los eventos de dominio y haz que el
suscriptor de cada nodo los vuelva a `send` a su `EventBus` local. El caso de un solo nodo
(el caso común) no necesita nada de esto.

Dimensiona también `EventBus::new(capacity)` para tu tasa de ráfaga: es el búfer por
suscriptor, y un cliente que se rezaga más allá de `capacity` recibe una
señal `Lagged` en lugar de un crecimiento de memoria ilimitado.

## Flags de características

```toml
# Cargo.toml — both are in `batteries`, not in the default set.
rustango = { version = "0.99", features = ["sse", "websocket"] }
```

- **`sse`** — el bus de difusión `EventBus` (sin dependencias extra). Suficiente
  para SSE, ya que el formato de cable SSE proviene del propio `response::sse` de
  axum. No confundir con `rustango::events::EventBus`, un bus tipado de eventos de
  dominio siempre presente, con handlers async.
- **`websocket`** — el andamiaje `WsHub` / `ws_handler`; implica `sse` + `axum/ws`
  (y axum, no `admin`).
