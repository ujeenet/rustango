# WebSockets & SSE

Die meisten Requests sind einmalig: fragen, antworten, fertig. **Echtzeit**-Features sind die
Ausnahme — eine Live-Benachrichtigung, ein Fortschrittsbalken, ein Dashboard, das sich
selbst aktualisiert, ein Chat. Der Server muss zum Browser *pushen*, ohne gefragt zu werden.
**Rustango** gibt dir beide Push-Transporte auf einer Grundlage:

- **SSE (Server-Sent Events)** — ein Einweg-Stream, Server → Browser, über schlichtes
  HTTP. Die eingebaute `EventSource` des Browsers verbindet sich automatisch neu. Das Einfachste,
  was funktioniert; verwende es für Benachrichtigungen, Fortschritt, Live-Zähler, Feeds.
- **WebSockets** — ein Vollduplex-Kanal, beide Richtungen. Verwende ihn, wenn der
  Client auch sendet (Chat, kollaboratives Editieren, Präsenz).

Beide fächern sich über denselben In-Process-**Broadcast-Bus** ([`EventBus`]) auf, sodass
„sende dies an jeden verbundenen Client" ein einziger Aufruf ist, unabhängig vom Transport.

> **Quelle:** `rustango::http::sse` (`EventBus`) — hinter dem **`sse`**-Feature; und
> `rustango::http::ws` (`WsHub`, `WsConfig`, `ws_handler`) — hinter dem
> **`websocket`**-Feature (impliziert `sse` + `axum/ws`). Beide sind in `batteries`,
> nicht im Standard-Feature-Set. Der Server→Client-Kanal des MCP-Servers
> (`rustango::mcp::transport`) ist ein Produktionskonsument der SSE-Seite.
>
> **Lauffähige Referenz:** Die maßgeblichen, aktuellen Snippets sind die
> Modul-Schnellstarts in `src/http/sse.rs` und `src/http/ws.rs`; das Auffächern des
> `EventBus` wird von den Unit-Tests in `src/http/sse.rs` abgedeckt.

> **Neu bei einem Begriff hier?** *SSE*, *WebSocket*, *broadcast*, *keep-alive/ping*,
> *back-pressure* — siehe das [Glossar](glossary.md).

## Inhaltsverzeichnis

- [SSE oder WebSocket — welches?](#sse-oder-websocket--welches)
- [Der Broadcast-Bus](#der-broadcast-bus)
- [Server-Sent Events](#server-sent-events)
- [WebSockets](#websockets)
- [Von anderswo senden](#von-anderswo-senden)
- [Ereignisse pro Benutzer](#ereignisse-pro-benutzer)
- [Über Prozesse hinweg](#über-prozesse-hinweg)
- [Auth & Mandantenfähigkeit](#auth--mandantenfähigkeit)
- [Skalierungshinweise](#skalierungshinweise)
- [Feature-Flags](#feature-flags)

---

## SSE oder WebSocket — welches?

| | **SSE** | **WebSocket** |
|---|---|---|
| Richtung | nur Server → Client | bidirektional |
| Transport | schlichtes HTTP (`text/event-stream`) | `ws://` / `wss://` Upgrade |
| Reconnect | automatisch (in `EventSource` eingebaut) | du übernimmst es (oder eine Client-Bibliothek tut es) |
| Proxys / Infra | nur HTTP — trivial proxybar | benötigt upgrade-fähige Proxys |
| Client-API | `new EventSource(url)` | `new WebSocket(url)` |
| Verwende es für | Benachrichtigungen, Fortschritt, Live-Zähler, Feeds | Chat, Präsenz, kollaboratives Editieren, alles, was der Client auch *sendet* |

**Faustregel:** Wenn der Client nur *empfängt*, verwende SSE — es ist weniger Code, verbindet sich automatisch neu und läuft über gewöhnliches HTTP. Greife nur dann zu einem WebSocket, wenn der Client auch *sendet*.

## Der Broadcast-Bus

Beide Transporte sitzen auf [`EventBus<T>`] — einem günstig zu klonenden Auffächer-Kanal. Ein
`send` erreicht jeden Abonnenten; langsame Abonnenten hinken hinterher, statt die
anderen zu blockieren. `T` ist dein eigener `Clone`-Nachrichtentyp.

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

`EventBus`-API: `new(capacity)`, `send(event) -> usize`, `subscribe() ->
broadcast::Receiver<T>`, `receiver_count() -> usize`.

## Server-Sent Events

Verdrahte den Bus mit einem SSE-Endpunkt über axums `Sse`-Response + einen
`async_stream::stream!`, der jede Broadcast-Nachricht als Event weiterleitet. Füge
`async-stream` und `futures` zu deiner `Cargo.toml` hinzu.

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

Browser — die eingebaute `EventSource` verbindet sich und reconnectet automatisch:

```js
const es = new EventSource('/events');
es.addEventListener('notification', (e) => {
  const n = JSON.parse(e.data);
  console.log(n.kind, n.message);
});
es.onerror = () => {/* EventSource retries automatically */};
```

## WebSockets

Für bidirektionalen Verkehr verwende [`WsHub`] + [`ws_handler`]. Der Hub umhüllt einen
`EventBus` und ergänzt Keep-Alive-Pings, JSON-(De-)Serialisierung und die Behandlung langsamer
Konsumenten; `ws_handler` betreibt eine Verbindung, bis der Client sich trennt.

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
    // Lehnt einen fremden `Origin` ab; begrenzt den Frame-Leser auf `max_message_bytes`.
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

**Tuning** über [`WsConfig`] (Builder-Methoden auf `WsHub`):

| Stellschraube | Standard | Wirkung |
|---|---|---|
| `.keepalive(Duration)` | 30 s | `Ping`-Intervall, mit oder ohne Verkehr; ein Peer, der nach einem Ping ein ganzes Intervall schweigt, wird geschlossen |
| `.on_message(fn(&str) -> Option<String>)` | keine | verarbeitet Client→Server-Text; gib `Some(reply)` zurück, um ein Echo **nur an diesen Client** zu senden (rufe `hub.broadcast(..)` für das Auffächern auf) |
| `.max_message_bytes(n)` | 1 MiB | schließt die Verbindung mit Code 1009 (zu groß), wenn eine Client-Nachricht dies überschreitet |
| `.max_connections(n)` | keine | höchstens so viele offene Sockets; darüber antwortet `upgrade` mit 503 |
| `.trusted_origins([..])` | keine | Origins außer dem eigenen Host der Anfrage, die einen Socket öffnen dürfen |

Jeder offene Socket belegt außerdem einen der `RUSTANGO_MAX_CONNECTIONS`-Plätze des Servers, bis er schließt.

**Langsame Konsumenten** werden nicht stillschweigend verworfen: einem hinterherhinkenden Client
wird mitgeteilt, dass er `n` Nachrichten verpasst hat, sodass er neu synchronisieren
oder weitermachen kann: er erhält den Text-Frame `{"_lagged": n}`. Binäre Frames des
Clients werden verworfen. Für eine ganze `WsConfig` auf einmal bauen Sie sie mit `WsConfig::default().with_keepalive(..)` (auch
`with_on_message`, `with_max_message_bytes`) und nutzen
`WsHub::with_config(bus, config)`; `hub.receiver_count()` zählt offene Sockets.

Beide nehmen [`Shutdown`] als Extractor. Stoppt der Server, endet ein SSE-Stream in `shutdown.cut(..)`, und ein Socket bekommt Close 1001 (going away). So wartet ein Deploy nicht bis zur Drain-Frist.

## Von anderswo senden

Der Bus/Hub ist `Clone` und lebt im Router-State, sodass jeder Teil deiner
App — ein Request-Handler, ein [Hintergrundjob](jobs.md), ein [Signal](models.md)-Empfänger —
zu jedem verbundenen Client pushen kann, indem er einen Klon hält und
`bus.send(..)` / `hub.broadcast(..)` aufruft. Ein häufiges Muster: Ein Job endet → er broadcastet eine
„erledigt"-Benachrichtigung → der offene SSE-Stream des Browsers aktualisiert die UI.

Ein `EventBus` kann **sowohl** eine SSE-Route als auch eine WebSocket-Route zugleich unterlegen —
`WsHub::bus()` reicht dir den zugrunde liegenden Bus, um ihn mit einem SSE-Handler zu teilen, sodass
Clients auf beiden Transporten denselben Stream sehen.

## Ereignisse pro Benutzer

`KeyedEventBus<K, T>` gibt jedem Key, etwa einer Benutzer- oder Konto-ID, ein
eigenes Topic: `send(&key, event)` erreicht nur die Abonnenten dieses Keys, und
ein Topic lebt nur, solange jemand abonniert. Eine `Subscription` liest mit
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

**Lag-Vertrag.** `Recv::Resync` bedeutet, dass Ereignisse verpasst wurden: Der
Abonnent lag mehr als `capacity` zurück, oder (bei `PgEventBus`) die
Datenbankverbindung ist abgerissen. Nichts wird nachgeliefert; der Client lädt
daher neu, was er anzeigt, und hört weiter zu. `recv()` gibt `None`, sobald der
Bus weg ist.

## Über Prozesse hinweg

`PgEventBus<K, T>` (Features `sse` + `postgres`) ist der Keyed-Bus über
PostgreSQL `LISTEN`/`NOTIFY`, sodass ein Worker in einem anderen Prozess
publizieren kann:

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

- `K` und `T` reisen als JSON; ein Ereignis über PostgreSQLs 8000-Byte-Grenze
  wird abgelehnt (`BusError::TooLarge`). Sende eine ID und lass den Client den
  Rest abholen.
- In einem `atomic`-Block auf demselben Pool geht `publish` beim Commit hinaus
  und bei einem Rollback gar nicht.
- Eine verlorene Verbindung wird neu geöffnet, und jeder Abonnent bekommt
  `Recv::Resync`.
- `LISTEN` und `NOTIFY` brauchen keine Berechtigung und gelten datenbankweit;
  der Kanal auf der Leitung ist daher ein HMAC aus dem Namen und dem Schema des
  Pools unter `secret`. SQL ohne das Secret, etwa die Rolle eines
  Schema-Tenants, kann weder mithören noch etwas einschleusen, und ein Bus auf
  einem schema-gescopten Pool hört nur sein eigenes Schema. Tenants mit eigener
  Datenbank sind ohnehin getrennt.
- Jeder Bus hält eine Verbindung seines Pools für `LISTEN`: Baue einen pro
  Prozess (er ist `Clone`), nicht einen pro Request.

## Auth & Mandantenfähigkeit

Ein Browser sendet Cookies bei einem Cross-Origin-WebSocket-Handshake mit, und der CSRF-Layer überspringt ein GET, daher prüft `WsHub::upgrade` den `Origin` selbst: Er muss der eigene Host der Anfrage sein oder in `.trusted_origins(..)` stehen (gleiche Syntax wie `csrf_trusted_origins`, einschließlich `https://*.example.com`), sonst `403`. Ein Client, der keinen `Origin` sendet (kein Browser), wird durchgelassen. Ein handgeschriebenes `on_upgrade` hat keine Prüfung: Mach dort dasselbe.

Die SSE/WS-Routen sind gewöhnliche axum-Routen — lege deine übliche Auth darüber
(Session, [JWT](auth-jwt-api.md), [API-Key](auth-api-keys.md)) genauso, wie du es
bei jedem Handler tätest; füge den Extractor zur Route hinzu und lehne ab, bevor
abonniert wird. In einer mandantenfähigen App löse den Mandanten auf der Verbindung auf und verwende
einen **Bus pro Mandant** (oder filtere Nachrichten nach Mandant), sodass die Events eines
Mandanten nie die Clients eines anderen erreichen. Der [MCP-Server](mcp.md) tut genau
dies — sein authentifizierter, agentenbezogener SSE-Kanal baut auf dieser selben `sse`-Grundlage auf.

## Skalierungshinweise

`EventBus` ist ein **In-Process**-`tokio::sync::broadcast` — das Auffächern ist sofortig
und sperrleicht, aber es erreicht nur Clients, die mit *diesem* Prozess verbunden sind. Du betreibst
mehrere App-Instanzen hinter einem Load Balancer? Ein mit Knoten A verbundener Client
sieht kein Event, das auf Knoten B gesendet wurde. Um über Knoten hinweg aufzufächern, überbrücke
den Bus zu einem externen Pub/Sub (z. B. Redis) — veröffentliche Domänen-Events dort und lass den
Abonnenten jedes Knotens sie erneut auf seinen lokalen `EventBus` `send`en. Der Ein-Knoten-Fall
(der häufige Fall) braucht nichts davon.

Bemesse außerdem `EventBus::new(capacity)` für deine Spitzenrate: es ist der Puffer pro
Abonnent, und ein Client, der weiter als `capacity` zurückfällt, erhält ein
`Lagged`-Signal statt unbeschränkten Speicherwachstums.

## Feature-Flags

```toml
# Cargo.toml — both are in `batteries`, not in the default set.
rustango = { version = "0.97", features = ["sse", "websocket"] }
```

- **`sse`** — der `EventBus`-Broadcast-Bus (keine zusätzlichen Abhängigkeiten).
  Ausreichend für SSE, da das SSE-Drahtformat aus axums eigenem `response::sse`
  stammt. Nicht zu verwechseln mit `rustango::events::EventBus`, einem stets
  vorhandenen typisierten Bus für Domain-Events mit async Handlern.
- **`websocket`** — das `WsHub` / `ws_handler`-Gerüst; impliziert `sse` + `axum/ws`
  (und axum, nicht `admin`).
