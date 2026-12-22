# WebSockets & SSE

La plupart des requêtes sont ponctuelles : on demande, on répond, terminé. Les fonctionnalités
**temps réel** sont l'exception — une notification en direct, une barre de progression, un tableau
de bord qui se met à jour tout seul, un chat. Le serveur doit *pousser* vers le navigateur sans
qu'on le lui demande. **Rustango** vous offre les deux transports de push sur une seule fondation :

- **SSE (Server-Sent Events)** — un flux unidirectionnel, serveur → navigateur, sur du HTTP simple.
  L'`EventSource` intégré au navigateur se reconnecte automatiquement. La chose la plus simple qui
  fonctionne ; utilisez-le pour les notifications, la progression, les compteurs en direct, les
  flux.
- **WebSockets** — un canal full-duplex, dans les deux sens. Utilisez-le quand le
  client envoie aussi (chat, édition collaborative, présence).

Les deux se diffusent à travers le même **bus de diffusion** en processus ([`EventBus`]), si bien
que « envoyer ceci à chaque client connecté » est un seul appel quel que soit le transport.

> **Source :** `rustango::http::sse` (`EventBus`) — derrière la fonctionnalité **`sse`** ; et
> `rustango::http::ws` (`WsHub`, `WsConfig`, `ws_handler`) — derrière la
> fonctionnalité **`websocket`** (implique `sse` + `axum/ws`). Les deux sont dans `batteries`,
> pas dans l'ensemble de fonctionnalités par défaut. Le canal serveur→client du serveur MCP
> (`rustango::mcp::transport`) est un consommateur de production du côté SSE.
>
> **Référence exécutable :** les snippets faisant autorité et à jour sont les
> guides de démarrage rapide des modules dans `src/http/sse.rs` et `src/http/ws.rs` ; la diffusion de
> l'`EventBus` est couverte par les tests unitaires dans `src/http/sse.rs`.

> **Un terme vous est inconnu ?** *SSE*, *WebSocket*, *broadcast*, *keep-alive/ping*,
> *back-pressure* — voir le [glossaire](glossary.md).

## Table des matières

- [SSE ou WebSocket — lequel ?](#sse-ou-websocket--lequel-)
- [Le bus de diffusion](#le-bus-de-diffusion)
- [Server-Sent Events](#server-sent-events)
- [WebSockets](#websockets)
- [Envoyer depuis ailleurs](#envoyer-depuis-ailleurs)
- [Événements par utilisateur](#événements-par-utilisateur)
- [Entre processus](#entre-processus)
- [Auth & multi-locataire](#auth--multi-locataire)
- [Notes de mise à l'échelle](#notes-de-mise-à-léchelle)
- [Drapeaux de fonctionnalités](#drapeaux-de-fonctionnalités)

---

## SSE ou WebSocket — lequel ?

| | **SSE** | **WebSocket** |
|---|---|---|
| Direction | serveur → client uniquement | bidirectionnel |
| Transport | HTTP simple (`text/event-stream`) | mise à niveau `ws://` / `wss://` |
| Reconnexion | automatique (intégrée à `EventSource`) | à votre charge (ou une bibliothèque cliente le fait) |
| Proxys / infra | juste du HTTP — proxifié trivialement | nécessite des proxys conscients de la mise à niveau |
| API cliente | `new EventSource(url)` | `new WebSocket(url)` |
| À utiliser pour | notifications, progression, compteurs en direct, flux | chat, présence, édition collaborative, tout ce que le client *envoie* aussi |

**Règle empirique :** si le client ne fait que *recevoir*, utilisez SSE — c'est moins de code, ça se reconnecte automatiquement, et ça roule sur du HTTP ordinaire. Tournez-vous vers un WebSocket seulement quand le client *envoie* aussi.

## Le bus de diffusion

Les deux transports reposent sur [`EventBus<T>`] — un canal de diffusion peu coûteux à cloner. Un
seul `send` atteint chaque abonné ; les abonnés lents prennent du retard plutôt que de bloquer les
autres. `T` est votre propre type de message `Clone`.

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

API d'`EventBus` : `new(capacity)`, `send(event) -> usize`, `subscribe() ->
broadcast::Receiver<T>`, `receiver_count() -> usize`.

## Server-Sent Events

Câblez le bus à un point d'accès SSE avec la réponse `Sse` d'axum + un
`async_stream::stream!` qui transmet chaque message de diffusion en tant qu'événement. Ajoutez
`async-stream` et `futures` à votre `Cargo.toml`.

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

Navigateur — l'`EventSource` intégré se connecte et se reconnecte automatiquement :

```js
const es = new EventSource('/events');
es.addEventListener('notification', (e) => {
  const n = JSON.parse(e.data);
  console.log(n.kind, n.message);
});
es.onerror = () => {/* EventSource retries automatically */};
```

## WebSockets

Pour du trafic bidirectionnel, utilisez [`WsHub`] + [`ws_handler`]. Le hub enveloppe un
`EventBus` et ajoute des pings keep-alive, la (dé)sérialisation JSON, et la gestion des
consommateurs lents ; `ws_handler` fait tourner une connexion jusqu'à ce que le client se
déconnecte.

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
    // Refuse un `Origin` étranger ; plafonne le lecteur de trames à `max_message_bytes`.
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

**Réglage** via [`WsConfig`] (méthodes de builder sur `WsHub`) :

| Réglage | Défaut | Effet |
|---|---|---|
| `.keepalive(Duration)` | 30 s | intervalle de `Ping`, trafic ou pas ; un pair muet pendant tout un intervalle après un ping est fermé |
| `.on_message(fn(&str) -> Option<String>)` | aucun | gère le texte client→serveur ; renvoyez `Some(reply)` pour renvoyer un écho **à ce client uniquement** (appelez `hub.broadcast(..)` pour la diffusion) |
| `.max_message_bytes(n)` | 1 MiB | ferme la connexion avec le code 1009 (trop grand) si un message client dépasse cette limite |
| `.max_connections(n)` | aucune | sockets ouverts au plus ; au-delà `upgrade` répond 503 |
| `.trusted_origins([..])` | aucun | origines, en plus de l'hôte propre de la requête, qui peuvent ouvrir un socket |

Chaque socket ouvert occupe aussi l'une des places `RUSTANGO_MAX_CONNECTIONS` du serveur jusqu'à sa fermeture.

**Les consommateurs lents** ne sont pas abandonnés en silence : un client à la traîne se voit dire
qu'il a manqué `n` messages afin qu'il puisse se resynchroniser ou continuer : il
reçoit la trame texte `{"_lagged": n}`. Les trames binaires du client sont
ignorées. Pour passer une `WsConfig` complète, construisez-la avec `WsConfig::default().with_keepalive(..)` (aussi
`with_on_message`, `with_max_message_bytes`) et utilisez
`WsHub::with_config(bus, config)` ; `hub.receiver_count()` compte les sockets ouverts.

Les deux prennent [`Shutdown`] comme extracteur. À l'arrêt du serveur, un flux SSE enveloppé dans `shutdown.cut(..)` se termine et un socket reçoit Close 1001 (going away) : un déploiement n'attend pas la fin du délai de drain.

## Envoyer depuis ailleurs

Le bus/hub est `Clone` et vit dans le state du routeur, si bien que n'importe quelle partie de votre
application — un handler de requête, une [tâche d'arrière-plan](jobs.md), un récepteur de
[signal](models.md) — peut pousser vers chaque client connecté en tenant un clone et en appelant
`bus.send(..)` / `hub.broadcast(..)`. Un motif courant : une tâche se termine → elle diffuse une
notification « terminé » → le flux SSE ouvert du navigateur met l'UI à jour.

Un seul `EventBus` peut soutenir **à la fois** une route SSE et une route WebSocket en même temps —
`WsHub::bus()` vous remet le bus sous-jacent à partager avec un handler SSE, si bien que les
clients sur l'un ou l'autre transport voient le même flux.

## Événements par utilisateur

`KeyedEventBus<K, T>` donne à chaque clé, comme un identifiant d'utilisateur ou
de compte, son propre topic : `send(&key, event)` n'atteint que les abonnés de
cette clé, et un topic ne vit que tant que quelqu'un y est abonné. Une
`Subscription` lit avec `recv()` :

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

**Contrat de retard.** `Recv::Resync` signifie que des événements ont été
manqués : l'abonné a pris plus de `capacity` de retard, ou (sur `PgEventBus`) la
connexion à la base de données est tombée. Rien n'est rejoué ; le client
recharge donc ce qu'il affiche et continue d'écouter. `recv()` renvoie `None`
une fois le bus disparu.

## Entre processus

`PgEventBus<K, T>` (fonctionnalités `sse` + `postgres`) est le bus à clés
au-dessus de `LISTEN`/`NOTIFY` de PostgreSQL, si bien qu'un worker d'un autre
processus peut publier :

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

- `K` et `T` circulent en JSON ; un événement dépassant la limite de 8000 octets
  de PostgreSQL est refusé (`BusError::TooLarge`). Envoyez un identifiant et
  laissez le client récupérer le reste.
- Dans un bloc `atomic` sur le même pool, `publish` part au commit et pas du
  tout en cas de rollback.
- Une connexion perdue est rouverte, et chaque abonné reçoit `Recv::Resync`.
- `LISTEN` et `NOTIFY` ne demandent aucun privilège et valent pour toute la base
  de données ; le canal sur le fil est donc un HMAC du nom et du schéma du pool
  sous `secret`. Du SQL sans le secret, comme le rôle d'un tenant en schéma, ne
  peut ni écouter ni injecter, et un bus sur un pool limité à un schéma
  n'entend que son propre schéma. Les tenants ayant leur propre base de données
  sont de toute façon séparés.
- Chaque bus garde une connexion de son pool pour `LISTEN` : construisez-en un
  par processus (il est `Clone`), pas un par requête.

## Auth & multi-locataire

Un navigateur envoie les cookies lors d'un handshake WebSocket inter-origine et la couche CSRF saute un GET, donc `WsHub::upgrade` vérifie lui-même l'`Origin` : il doit être l'hôte propre de la requête ou figurer dans `.trusted_origins(..)` (même syntaxe que `csrf_trusted_origins`, `https://*.example.com` inclus), sinon `403`. Un client qui n'envoie pas d'`Origin` (pas un navigateur) passe. Un `on_upgrade` écrit à la main n'a pas cette vérification : faites de même.

Les routes SSE/WS sont des routes axum ordinaires — superposez-y votre auth habituelle
(session, [JWT](auth-jwt-api.md), [clé d'API](auth-api-keys.md)) exactement comme vous le
feriez pour n'importe quel handler ; ajoutez l'extracteur à la route et rejetez avant de
s'abonner. Dans une application multi-locataire, résolvez le locataire sur la connexion et utilisez
un **bus par locataire** (ou filtrez les messages par locataire) afin que les événements d'un
locataire n'atteignent jamais les clients d'un autre. Le [serveur MCP](mcp.md) fait exactement
cela — son canal SSE authentifié et par agent est construit sur cette même fondation `sse`.

## Notes de mise à l'échelle

`EventBus` est un `tokio::sync::broadcast` **en processus** — la diffusion est instantanée
et légère en verrous, mais elle n'atteint que les clients connectés à *ce* processus. Vous exécutez
plusieurs instances d'application derrière un équilibreur de charge ? Un client connecté au nœud A
ne verra pas un événement envoyé sur le nœud B. Pour diffuser à travers les nœuds, faites le pont
entre le bus et un pub/sub externe (par ex. Redis) — publiez-y les événements métier et faites en
sorte que le souscripteur de chaque nœud les re-`send` vers son `EventBus` local. Le cas
mono-nœud (le cas courant) n'a besoin de rien de tout cela.

Dimensionnez aussi `EventBus::new(capacity)` pour votre débit en pointe : c'est le tampon par
abonné, et un client qui prend plus de retard que `capacity` reçoit un
signal `Lagged` plutôt qu'une croissance mémoire illimitée.

## Drapeaux de fonctionnalités

```toml
# Cargo.toml — both are in `batteries`, not in the default set.
rustango = { version = "0.98", features = ["sse", "websocket"] }
```

- **`sse`** — le bus de diffusion `EventBus` (aucune dépendance en plus). Suffisant
  pour SSE, puisque le format de fil SSE provient du `response::sse` propre à axum.
  À ne pas confondre avec `rustango::events::EventBus`, un bus typé d'événements
  métier toujours présent, avec des handlers async.
- **`websocket`** — l'échafaudage `WsHub` / `ws_handler` ; implique `sse` + `axum/ws`
  (et axum, pas `admin`).
