# Events: signals, live updates, WebSockets

This tells other code that something happened: other functions in your app (signals), or browsers that are connected right now (Server-Sent Events and WebSockets). Cargo features: `signals`, `sse`, `websocket`; other names: hooks, observers, pub/sub, push, real time, broadcast.

## When to use

- Signals: one part of the app reacts to a write in another part.
- SSE: the server tells browsers something. WebSocket: both sides talk.
- For work that must not be lost use a [job](jobs.md): an event nobody hears is gone.

## Cargo feature

`signals`, `sse`, `websocket` (all in `batteries`).

## Example

```rust
use std::convert::Infallible;

use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use rustango::http::sse::{EventBus, KeyedEventBus, Recv};
use rustango::orm::signals::{connect_post_save, send_post_save, PostSaveContext};
use rustango::prelude::*;
use rustango::server::shutdown::Shutdown;

#[derive(Model, Clone)]
pub struct Post { title: String }

/// GET /events: every browser gets each message.
async fn events(
    stop: Shutdown,
    State(bus): State<EventBus<String>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let mut rx = bus.subscribe();
    let stream = async_stream::stream! {
        while let Ok(msg) = rx.recv().await { yield Ok(Event::default().data(msg)); }
    };
    Sse::new(stop.cut(stream)).keep_alive(KeepAlive::default())
}

#[tokio::main]
async fn main() {
    connect_post_save::<Post, _, _>(|post, _ctx| async move { println!("{}", post.title) });
    let post = Post { title: "Hi".into() };
    // After post.save(&pool): saving does not send it for you.
    send_post_save(&post, PostSaveContext { created: true }).await;

    let bus: EventBus<String> = EventBus::new(100);
    let route = axum::routing::get(events);
    let _app: axum::Router = axum::Router::new().route("/events", route).with_state(bus);
    // One topic per user.
    let users: KeyedEventBus<i64, String> = KeyedEventBus::new(100);
    let mut ada = users.subscribe(7);
    users.send(&7, "for Ada".to_owned());
    assert!(matches!(ada.recv().await, Some(Recv::Event(_))));
}
```

Your `Cargo.toml` needs `async-stream` and `futures-util` for the SSE part.

## Options

- WebSocket: `WsHub::new(bus).keepalive(..)` and `ws_handler`, see the guide.
- Several servers: `ClusterEventBus` on any database, see [live events](live-events.md).
- Requests: `RequestSignalsLayer` with `connect_request_started` and `connect_request_finished`.

## Errors

- `Recv::Resync`: the browser missed events and must load its state again. `BusError::TooLarge`: over 8000 bytes, send an id instead.

## Traps

- No ORM write sends a signal by itself. Call `send_post_save(..)` after the save, or after the commit.
- `EventBus` lives in one process. A browser on another server hears nothing: use a [`ClusterEventBus`](live-events.md).
- Check the login before `subscribe`, and use the tenant and the user as the key.

## Full guide

[SSE and WebSockets](https://github.com/ujeenet/rustango/blob/main/docs/websockets.md) · [Signals](https://github.com/ujeenet/rustango/blob/main/docs/orm.md#signals)
