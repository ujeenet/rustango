# WebSockets & SSE

Most requests are one-shot: ask, answer, done. **Real-time** features are the
exception — a live notification, a progress bar, a dashboard that updates
itself, a chat. The server needs to *push* to the browser without being asked.
**Rustango** gives you both push transports on one foundation:

- **SSE (Server-Sent Events)** — a one-way stream, server → browser, over plain
  HTTP. The browser's built-in `EventSource` auto-reconnects. Simplest thing
  that works; use it for notifications, progress, live counters, feeds.
- **WebSockets** — a full-duplex channel, both directions. Use it when the
  client also sends (chat, collaborative editing, presence).

Both fan out through the same in-process **broadcast bus** ([`EventBus`]), so
"send this to every connected client" is one call regardless of transport.

> **Source:** `rustango::http::sse` (`EventBus`) — behind the **`sse`** feature; and
> `rustango::http::ws` (`WsHub`, `WsConfig`, `ws_handler`) — behind the
> **`websocket`** feature (implies `sse` + `axum/ws`). Both are in `batteries`,
> not in the default feature set. The MCP server's server→client channel
> (`rustango::mcp::transport`) is a production consumer of the SSE side.
>
> **Runnable reference:** the authoritative, up-to-date snippets are the module
> quick-starts in `src/http/sse.rs` and `src/http/ws.rs`; `EventBus`'s fan-out is covered
> by the unit tests in `src/http/sse.rs`.

> **New to a term here?** *SSE*, *WebSocket*, *broadcast*, *keep-alive/ping*,
> *back-pressure* — see the [glossary](glossary.md).

## Table of contents

- [SSE or WebSocket — which?](#sse-or-websocket--which)
- [The broadcast bus](#the-broadcast-bus)
- [Server-Sent Events](#server-sent-events)
- [WebSockets](#websockets)
- [Sending from elsewhere](#sending-from-elsewhere)
- [Per-user events](#per-user-events)
- [Across processes](#across-processes)
- [Auth & tenancy](#auth--tenancy)
- [Scaling notes](#scaling-notes)
- [Feature flags](#feature-flags)

---

## SSE or WebSocket — which?

| | **SSE** | **WebSocket** |
|---|---|---|
| Direction | server → client only | bidirectional |
| Transport | plain HTTP (`text/event-stream`) | `ws://` / `wss://` upgrade |
| Reconnect | automatic (built into `EventSource`) | you handle it (or a client lib does) |
| Proxies / infra | just HTTP — trivially proxied | needs upgrade-aware proxies |
| Client API | `new EventSource(url)` | `new WebSocket(url)` |
| Use it for | notifications, progress, live counters, feeds | chat, presence, collaborative editing, anything the client also *sends* |

**Rule of thumb:** if the client only *receives*, use SSE — it's less code, auto-reconnects, and rides ordinary HTTP. Reach for a WebSocket only when the client also *sends*.

## The broadcast bus

Both transports sit on [`EventBus<T>`] — a cheap-to-clone fan-out channel. One
`send` reaches every subscriber; slow subscribers lag rather than blocking the
others. `T` is your own `Clone` message type.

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

`EventBus` API: `new(capacity)`, `send(event) -> usize`, `subscribe() ->
broadcast::Receiver<T>`, `receiver_count() -> usize`.

## Server-Sent Events

Wire the bus to an SSE endpoint with axum's `Sse` response + an
`async_stream::stream!` that forwards each broadcast message as an event. Add
`async-stream` and `futures` to your `Cargo.toml`.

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

Browser — the built-in `EventSource` connects and auto-reconnects:

```js
const es = new EventSource('/events');
es.addEventListener('notification', (e) => {
  const n = JSON.parse(e.data);
  console.log(n.kind, n.message);
});
es.onerror = () => {/* EventSource retries automatically */};
```

## WebSockets

For bidirectional traffic, use [`WsHub`] + [`ws_handler`]. The hub wraps an
`EventBus` and adds keep-alive pings, JSON (de)serialization, and slow-consumer
handling; `ws_handler` runs one connection until the client disconnects.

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
    // Refuses a foreign `Origin`; caps the frame reader at `max_message_bytes`.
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

**Tuning** via [`WsConfig`] (builder methods on `WsHub`):

| Knob | Default | Effect |
|---|---|---|
| `.keepalive(Duration)` | 30 s | `Ping` interval, busy or idle; a peer silent for a whole interval after a ping is closed |
| `.on_message(fn(&str) -> Option<String>)` | none | handle client→server text; return `Some(reply)` to echo **to that client only** (call `hub.broadcast(..)` for fan-out) |
| `.max_message_bytes(n)` | 1 MiB | close the connection with code 1009 (too big) if a client message exceeds this |
| `.max_connections(n)` | none | open sockets at most; past it `upgrade` answers 503 |
| `.trusted_origins([..])` | none | origins besides the request's own host that may open a socket |

Every open socket also holds one of the server's `RUSTANGO_MAX_CONNECTIONS`
slots until it closes.

**Slow consumers** don't get silently dropped: a lagging client is told it
missed `n` messages so it can resync or carry on: it gets the text frame
`{"_lagged": n}`. Binary frames from the client are dropped. To pass a full
`WsConfig` at once, build it with `WsConfig::default().with_keepalive(..)` (also
`with_on_message`, `with_max_message_bytes`) and use `WsHub::with_config(bus, config)`; `hub.receiver_count()`
counts open sockets.

Both take [`Shutdown`] as an extractor. When the server stops, an SSE stream wrapped in `shutdown.cut(..)` ends and a socket gets Close 1001 (going away), so a deploy does not wait out the drain deadline.

## Sending from elsewhere

The bus/hub is `Clone` and lives in router state, so any part of your app —
a request handler, a [background job](jobs.md), a [signal](models.md) receiver —
can push to every connected client by holding a clone and calling `bus.send(..)`
/ `hub.broadcast(..)`. A common pattern: a job finishes → it broadcasts a
"done" notification → the browser's open SSE stream updates the UI.

One `EventBus` can back **both** an SSE route and a WebSocket route at once —
`WsHub::bus()` hands you the underlying bus to share with an SSE handler, so
clients on either transport see the same stream.

## Per-user events

`KeyedEventBus<K, T>` gives each key, such as a user or account id, its own
topic: `send(&key, event)` reaches only that key's subscribers, and a topic
lives only while someone subscribes. A `Subscription` reads with `recv()`:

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

**Lag contract.** `Recv::Resync` means events were missed: the subscriber fell
more than `capacity` behind, or (on a `ClusterEventBus`) the database was
away or the table grew too fast. Nothing is replayed, so the client reloads what it shows and keeps
listening. `recv()` gives `None` once the bus is gone.

## Across processes

A `KeyedEventBus` lives in one process. `ClusterEventBus<K, T>` is the same bus
for all of them: a worker, or another pod, publishes and your open streams get
it. It carries events in one of two ways:

| | `connect_postgres` | `table` |
|---|---|---|
| Database | PostgreSQL | any |
| How | `LISTEN`/`NOTIFY` | rows in `rustango_events` |
| Delay | almost none | up to a second |
| Cost | one open connection per bus | one small query a second, only while someone listens |

`PgEventBus` is the old name of the same type.

Both take an `EventChannel`. It says three things: whose events these are (an
`EventScope`: one tenant, or the whole app), the channel's name, and the secret
that signs them. Every process passes the same three.

| `EventChannel` | Default | Meaning |
|---|---|---|
| `new(scope, name, &secret)` | required | The app's name in the scope and `name` are 1 to 63 bytes each |
| `.capacity(n)` | 64 | Events one subscriber may fall behind before it gets `Recv::Resync` |
| `.previous_secret(&old)` | none | Also read events signed with `old`, while you change the secret |

`EventScope::global("shop")` is the whole app `shop`;
`EventScope::tenant("shop", &tenant)` is one tenant in it.

### PostgreSQL: `connect_postgres`

```rust
use rustango::auth::signed_cookie::SessionSecret;
use rustango::http::sse::{ClusterEventBus, EventChannel, EventScope};

// The same in every process:
let secret = SessionSecret::require_from_env()?;
let channel =
    EventChannel::new(EventScope::global("shop"), "notifications", &secret).capacity(100);
let bus: ClusterEventBus<i64, Notification> =
    ClusterEventBus::connect_postgres(&pool, channel).await?;

let mut sub = bus.subscribe(user.id);            // web process
bus.publish(&user.id, &notification).await?;      // any process
```

- `K` and `T` travel as JSON; an event over PostgreSQL's 8000-byte limit is
  refused (`BusError::TooLarge`). Send an id and let the client fetch the rest.
- Inside an `atomic` block on the same pool, `publish` goes out at the commit
  and not at all on a rollback.
- A lost connection is re-opened, and every subscriber gets `Recv::Resync`.
- `LISTEN` and `NOTIFY` need no privilege and are database-wide, so the
  channel on the wire is an HMAC of the name, the scope and the pool's schema
  under `secret`. SQL without the secret, such as a schema tenant's role, can
  neither listen in nor inject, and a bus on a schema-scoped pool only hears
  its own schema. Tenants with their own database are apart anyway.
- Each bus keeps one connection of its pool for `LISTEN`: build one per
  process (it is `Clone`), not one per request.
- `ClusterEventBus::connect(&pool, name, capacity, &secret)` is the older form.
  It is deprecated and uses a channel of its own: a `connect` bus and a
  `connect_postgres` bus do not hear each other.

### Any database: `table`

Think of a notice board. A publisher pins a note on it (a row in
`rustango_events`), and each process looks at the board once a second.

```rust
use rustango::http::sse::{ClusterEventBus, EventChannel, EventScope};

// One tenant's bus, on the tenant's own database. `tenant` is a `TenantSlug`;
// an app without tenants uses `EventScope::global("shop")`.
let channel = EventChannel::new(EventScope::tenant("shop", &tenant), "orders", &secret);
let bus: ClusterEventBus<i64, Notification> = ClusterEventBus::table(&pool, channel)?;

let mut sub = bus.subscribe(user.id);
bus.publish(&user.id, &notification).await?;
```

`"shop"` is the app and `"orders"` the channel. Another tenant, or another app
on the same database, never gets the events.

- `migrate` creates the table: in the single database, or in every tenant.
  An app that never runs `migrate` runs `manage createeventstable`, or calls
  `sse::ensure_events_table(&pool)` at boot.
- Nobody listens, nothing runs. The first `subscribe` starts one poller for the
  table, whatever the number of buses on it, and it stops after the last one.
  A tenant without an open stream costs no query.
- A new subscriber gets events from its first poll on, not older ones.
- Inside an `atomic` block the row commits with the block. A block that commits
  late is still delivered: the poller remembers the ids it did not see and asks
  for them for ten minutes. So events can arrive out of order.
- You get `Recv::Resync` when more than 1000 events came in one second (and once
  more five seconds later, for blocks that were still open), when the process
  or the database was away for more than five minutes, when the table was not
  there at the first `subscribe`, or when it was made anew.
- Rows are deleted after ten minutes: by the pollers, and by a publisher about
  once a minute, in the background, so the table stays small when nobody
  listens. All times are the database's, so a wrong clock on a pod does no harm.
- `run-workers` never writes the registry. A bus on the registry's database
  stops it at start, and one made later gets `BusError::InRegistry`. Give the
  bus a tenant's pool.
- Each row is signed with `secret`, so a row written by plain SQL is dropped.
  To change the secret, add `.previous_secret(&old)` to the channel: both are then
  read. A process still on the old secret alone misses events sent with the new
  one until it is updated. Remove the old one once every process has the new one.
- The signature hides nothing. Whoever can read the table can read the events:
  send ids, not secrets.

The numbers above are fixed; `capacity` is yours.

What can go wrong, as `BusError`:

| Error | When | What to do |
|---|---|---|
| `NotPostgres` | `connect_postgres` on MySQL or SQLite | Use `table` |
| `Channel` | A channel or app name that is empty, over 63 bytes or has a NUL | Pick another name |
| `TooLarge` | An event over 7999 bytes, on both transports | Send an id |
| `Encode` | The event does not turn into JSON | Fix its `Serialize` |
| `Db` | The query failed, for example because `rustango_events` is missing | Run `migrate` or `manage createeventstable` |
| `InRegistry` | `run-workers`, with a bus on the tenant registry's database | Use the tenant's pool |

## Auth & tenancy

A browser sends cookies on a cross-origin WebSocket handshake and the CSRF
layer skips a GET, so `WsHub::upgrade` checks `Origin` itself: it must be the
request's own host or in `.trusted_origins(..)` (same syntax as
`csrf_trusted_origins`, `https://*.example.com` included), else `403`. A client
that sends no `Origin` (not a browser) is let through. A hand-written
`on_upgrade` has no check: do the same there.

The SSE/WS routes are ordinary axum routes — layer your usual auth on them
(session, [JWT](auth-jwt-api.md), [API key](auth-api-keys.md)) exactly as you
would any handler; add the extractor to the route and reject before subscribing.
In a multi-tenant app, resolve the tenant on the connection and use a
**per-tenant bus** (or filter messages by tenant) so one tenant's events never
reach another's clients. The [MCP server](mcp.md) does exactly this — its
authenticated, per-agent SSE channel is built on this same `sse` foundation.

## Scaling notes

`EventBus` is an **in-process** `tokio::sync::broadcast` — fan-out is instant
and lock-light, but it only reaches clients connected to *this* process. Running
multiple app instances behind a load balancer? A client connected to node A
won't see an event sent on node B. Use a
[`ClusterEventBus`](#across-processes): `connect_postgres` on PostgreSQL, `table` on any
database. Single-node (the common case) needs none of this.

Also size `EventBus::new(capacity)` for your burst rate: it's the per-subscriber
buffer, and a client that falls further behind than `capacity` gets a
`Lagged` signal rather than unbounded memory growth.

## Feature flags

```toml
# Cargo.toml — both are in `batteries`, not in the default set.
rustango = { version = "0.97", features = ["sse", "websocket"] }
```

- **`sse`** — the `EventBus` broadcast bus (no extra dependencies). Enough for
  SSE, since the SSE wire format comes from axum's own `response::sse`. Not to be
  confused with `rustango::events::EventBus`, an always-on typed bus of domain
  events with async handlers.
- **`websocket`** — the `WsHub` / `ws_handler` scaffold; implies `sse` + `axum/ws`
  (and axum, not `admin`).
