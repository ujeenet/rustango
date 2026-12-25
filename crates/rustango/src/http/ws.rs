//! WebSocket handler built on the SSE [`EventBus`].
//!
//! axum gives you the upgrade; this module adds what a server needs on
//! top of it:
//!
//! - **Fan-out**: every connected client gets every message sent to the
//!   [`crate::http::sse::EventBus`].
//! - **JSON**: messages are `Serialize` + `Deserialize` types, encoded
//!   and decoded for you.
//! - **Keep-alive**: a ping interval stops proxies from closing idle
//!   connections.
//! - **Slow clients**: a lagging client gets a `{"_lagged":n}` message
//!   instead of being dropped, so it can resync.
//! - **Shutdown**: a stopping server sends Close 1001 (going away).
//!
//! [`WsHub::upgrade`](crate::http::ws::WsHub::upgrade) refuses a handshake whose `Origin` is neither the
//! request's own host nor in [`WsHub::trusted_origins`](crate::http::ws::WsHub::trusted_origins), the rule the CSRF
//! layer applies to a POST, because the CSRF layer skips a GET and a page
//! on any site could otherwise open a socket with the visitor's cookies.
//! A bare `on_upgrade` has no such check; authenticate the user too.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::http::sse::EventBus;
//! use rustango::server::shutdown::Shutdown;
//! use rustango::http::ws::{ws_handler, WsHub};
//! use axum::{Router, extract::WebSocketUpgrade, response::Response};
//! use serde::{Serialize, Deserialize};
//!
//! #[derive(Clone, Serialize, Deserialize)]
//! struct Tick { value: i64 }
//!
//! let bus: EventBus<Tick> = EventBus::new(100);
//! let hub = WsHub::new(bus);
//!
//! async fn ws_route(
//!     ws: WebSocketUpgrade,
//!     shutdown: Shutdown,
//!     headers: HeaderMap,
//!     State(hub): State<WsHub<Tick>>,
//! ) -> Response {
//!     // Checks `Origin`, and applies `max_message_bytes` to the frame reader.
//!     hub.upgrade(ws, shutdown, &headers)
//! }
//!
//! let app = Router::new().route("/ws", get(ws_route)).with_state(hub);
//!
//! // From anywhere — fire one message at every connected client:
//! hub.broadcast(Tick { value: 42 });
//! ```
//!
//! [`EventBus`]: crate::http::sse::EventBus

use std::time::Duration;

use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket};
use futures_util::FutureExt as _;
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;

use crate::http::sse::EventBus;
use crate::server::shutdown::Shutdown;

/// Fans messages out to every connected WebSocket. Cheap to clone.
#[derive(Clone)]
pub struct WsHub<T: Clone + Send + 'static> {
    bus: EventBus<T>,
    config: WsConfig,
    /// Open-socket slots; `None` means no cap. See [`Self::max_connections`].
    slots: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    /// Origins besides the request's own host that may open a socket.
    trusted_origins: std::sync::Arc<[String]>,
}

/// Per-connection tuning knobs.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct WsConfig {
    /// How often to send a `Ping` frame, busy or idle. A peer silent for a
    /// whole interval after a ping is closed. A send may take the larger of
    /// this and 10 seconds. Default: 30 seconds.
    pub keepalive: Duration,
    /// Called for every text message from the client. Return
    /// `Some(reply)` to answer, `None` to ignore. Default: `None`,
    /// meaning server-push only.
    pub on_message: Option<fn(&str) -> Option<String>>,
    /// Close the connection with code 1009 if a message is larger than
    /// this. Default: 1 MiB. Only [`WsHub::upgrade`] enforces it before the
    /// message is buffered; a bare `on_upgrade` checks it afterwards.
    pub max_message_bytes: usize,
}

with_setters!(WsConfig {
    with_keepalive => keepalive: Duration,
    with_on_message => on_message: Option<fn(&str) -> Option<String>>,
    with_max_message_bytes => max_message_bytes: usize,
});

impl Default for WsConfig {
    fn default() -> Self {
        Self {
            keepalive: Duration::from_secs(30),
            on_message: None,
            max_message_bytes: 1024 * 1024,
        }
    }
}

impl<T: Clone + Send + Serialize + 'static> WsHub<T> {
    #[must_use]
    pub fn new(bus: EventBus<T>) -> Self {
        Self::with_config(bus, WsConfig::default())
    }

    #[must_use]
    pub fn with_config(bus: EventBus<T>, config: WsConfig) -> Self {
        Self {
            bus,
            config,
            slots: None,
            trusted_origins: std::sync::Arc::default(),
        }
    }

    /// Origins other than the request's own host that [`Self::upgrade`]
    /// accepts, in the CSRF layer's syntax (`https://app.example.com`,
    /// `https://*.example.com`). Use `CsrfConfig::trusted_origins`.
    #[must_use]
    pub fn trusted_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.trusted_origins = origins.into_iter().map(Into::into).collect();
        self
    }

    /// Hold at most `n` sockets open through [`Self::upgrade`]; past it
    /// the upgrade is a `503`. No cap by default.
    #[must_use]
    pub fn max_connections(mut self, n: usize) -> Self {
        let n = n.min(tokio::sync::Semaphore::MAX_PERMITS);
        self.slots = Some(std::sync::Arc::new(tokio::sync::Semaphore::new(n)));
        self
    }

    /// Set the keepalive interval. Shorter spots dead connections
    /// sooner; longer means less traffic. Default: 30 seconds.
    #[must_use]
    pub fn keepalive(mut self, interval: Duration) -> Self {
        self.config.keepalive = interval;
        self
    }

    /// Set the text-message handler. A `Some(reply)` goes back to that
    /// one client only. For fan-out, call [`Self::broadcast`].
    #[must_use]
    pub fn on_message(mut self, f: fn(&str) -> Option<String>) -> Self {
        self.config.on_message = Some(f);
        self
    }

    #[must_use]
    pub fn max_message_bytes(mut self, n: usize) -> Self {
        self.config.max_message_bytes = n;
        self
    }

    /// Upgrade with the frame and message reader capped at
    /// `max_message_bytes`, then run [`ws_handler`]. A bare
    /// `on_upgrade` reads up to 64 MiB before the size check (#1957).
    /// A cross-origin handshake (`headers` is the request's) is a `403`.
    #[must_use = "the upgrade response must be returned"]
    pub fn upgrade(
        &self,
        ws: axum::extract::WebSocketUpgrade,
        shutdown: Shutdown,
        headers: &axum::http::HeaderMap,
    ) -> axum::response::Response
    where
        T: DeserializeOwned,
    {
        use axum::response::IntoResponse as _;
        if !crate::forms::csrf::handshake_origin_allowed(headers, &self.trusted_origins) {
            return crate::http::api_errors::ApiError::forbidden("WebSocket Origin not allowed")
                .into_response();
        }
        let slot = match &self.slots {
            Some(slots) => match std::sync::Arc::clone(slots).try_acquire_owned() {
                Ok(slot) => Some(slot),
                Err(_) => {
                    return crate::http::api_errors::ApiError::unavailable(
                        "too many open WebSockets, try again",
                        1,
                    )
                    .into_response()
                }
            },
            None => None,
        };
        let hub = self.clone();
        let max = self.config.max_message_bytes;
        ws.max_message_size(max)
            .max_frame_size(max)
            .on_upgrade(move |socket| async move {
                ws_handler(socket, hub, shutdown).await;
                drop(slot);
            })
    }

    /// Send `event` to every connected client and return how many
    /// receivers saw it. With no clients it does nothing.
    pub fn broadcast(&self, event: T) -> usize {
        self.bus.send(event)
    }

    #[must_use]
    pub fn receiver_count(&self) -> usize {
        self.bus.receiver_count()
    }

    /// Borrow the [`EventBus`], for example to share it with an SSE
    /// handler.
    #[must_use]
    pub fn bus(&self) -> &EventBus<T> {
        &self.bus
    }
}

/// Drive one connected WebSocket. [`WsHub::upgrade`] calls it with
/// the size cap applied; call it yourself only if you set that cap:
///
/// ```ignore
/// ws.max_message_size(n).on_upgrade(move |socket| ws_handler(socket, hub.clone(), shutdown))
/// ```
///
/// A ping goes out every `keepalive`, traffic or not. It returns when the
/// client disconnects, sends nothing for a whole interval after a ping,
/// a send outlasts `max(keepalive, 10 s)`, or the bus closes. At
/// `shutdown` it sends Close 1001 first.
pub async fn ws_handler<T>(mut socket: WebSocket, hub: WsHub<T>, shutdown: Shutdown)
where
    T: Clone + Send + Serialize + DeserializeOwned + 'static,
{
    let mut rx = hub.bus.subscribe();
    // `interval` panics on zero, and `now + keepalive` on a huge value.
    let keepalive = hub
        .config
        .keepalive
        .clamp(Duration::from_millis(1), MAX_KEEPALIVE);
    let send_limit = send_timeout(keepalive);
    let on_message = hub.config.on_message;
    let max_bytes = hub.config.max_message_bytes;
    // Not reset by traffic, so a busy socket is pinged too.
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + keepalive, keepalive);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut awaiting_reply = false;
    let stopped = shutdown.stopped();
    tokio::pin!(stopped);

    loop {
        let step = tokio::select! {
            () = &mut stopped => Step::Stop,
            recv = rx.recv() => Step::Bus(recv),
            incoming = socket.recv() => Step::Peer(incoming),
            // `select!` picks among ready branches at random, so a reply
            // queued behind a long send may lose to the overdue tick: read it first.
            _ = ticks.tick() => match awaiting_reply.then(|| socket.recv().now_or_never()).flatten() {

                Some(incoming) => Step::Peer(incoming),
                None => Step::Tick,
            },
        };
        match step {
            // The server is stopping: say so, so the client reconnects elsewhere.
            Step::Stop => {
                let away = CloseFrame {
                    code: close_code::AWAY,
                    reason: "server shutting down".into(),
                };
                let _ = send(&mut socket, Message::Close(Some(away)), send_limit).await;
                return;
            }

            // Outbound: fan-out from the bus.
            Step::Bus(recv) => match recv {
                Ok(event) => {
                    let json = match serde_json::to_string(&event) {
                        Ok(j) => j,
                        Err(e) => {
                            tracing::warn!(target: "rustango::ws", error = %e, "ws: serialize event");
                            continue;
                        }
                    };
                    if !send(&mut socket, Message::Text(json.into()), send_limit).await {
                        return;
                    }
                }
                Err(RecvError::Lagged(n)) => {
                    // Tell the client it missed `n` events so it can resync.
                    let lagged = Message::Text(format!(r#"{{"_lagged":{n}}}"#).into());
                    if !send(&mut socket, lagged, send_limit).await {
                        return;
                    }
                }
                Err(RecvError::Closed) => return,
            },

            // Inbound: read the socket so disconnects show up quickly
            // and `on_message` can run. Any frame proves the peer is alive.
            Step::Peer(incoming) => {
                if matches!(incoming, Some(Ok(_))) {
                    awaiting_reply = false;
                }
                match incoming {
                    Some(Ok(Message::Text(t))) => {
                        if t.len() > max_bytes {
                            let _ = send(&mut socket, too_big(), send_limit).await;
                            return;
                        }
                        if let Some(handler) = on_message {
                            if let Some(reply) = handler(t.as_str()) {
                                if !send(&mut socket, Message::Text(reply.into()), send_limit).await
                                {
                                    return;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Binary(b))) => {
                        if b.len() > max_bytes {
                            let _ = send(&mut socket, too_big(), send_limit).await;
                            return;
                        }
                        // Binary frames are dropped; wrap ws_handler to handle them.
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if !send(&mut socket, Message::Pong(p), send_limit).await {
                            return;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Err(e)) => {
                        tracing::debug!(target: "rustango::ws", error = %e, "ws: recv error, closing");
                        if is_too_big(&e) {
                            let _ = send(&mut socket, too_big(), send_limit).await;
                        }
                        return;
                    }
                }
            }

            // Keepalive: no answer to the last ping in a whole interval
            // means a half-open peer.
            Step::Tick => {
                if awaiting_reply {
                    tracing::debug!(target: "rustango::ws", "ws: no pong within keepalive, closing");
                    return;
                }
                if !send(&mut socket, Message::Ping(Vec::new().into()), send_limit).await {
                    return;
                }
                awaiting_reply = true;
            }
        }
    }
}

/// What the connection loop does next.
enum Step<T> {
    Stop,
    Bus(Result<T, RecvError>),
    Peer(Option<Result<Message, axum::Error>>),
    Tick,
}

/// The Close frame for a message over `max_message_bytes`.
fn too_big() -> Message {
    Message::Close(Some(CloseFrame {
        code: close_code::SIZE,
        reason: "message too big".into(),
    }))
}

/// Whether the reader refused a frame or message over its size cap; the
/// socket can still send the Close frame then.
fn is_too_big(e: &axum::Error) -> bool {
    std::error::Error::source(e)
        .and_then(|inner| inner.downcast_ref::<tungstenite::Error>())
        .is_some_and(|inner| matches!(inner, tungstenite::Error::Capacity(_)))
}

/// Longest keepalive; a larger one (`Duration::MAX` for "no pings") is cut to it.
const MAX_KEEPALIVE: Duration = Duration::from_secs(365 * 24 * 3600);

/// Shortest time a send may take; a short keepalive must not drop slow readers.
const SEND_TIMEOUT_FLOOR: Duration = Duration::from_secs(10);

fn send_timeout(keepalive: Duration) -> Duration {
    keepalive.max(SEND_TIMEOUT_FLOOR)
}

/// Send `msg`, giving up after `limit` so a peer that stops reading
/// cannot hold the task. `false` means close.
async fn send(socket: &mut WebSocket, msg: Message, limit: Duration) -> bool {
    matches!(
        tokio::time::timeout(limit, socket.send(msg)).await,
        Ok(Ok(()))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
    struct Tick {
        value: i64,
    }

    /// `upgrade` caps the frame reader: a frame header announcing more
    /// than `max_message_bytes` closes the socket at once instead of
    /// waiting to buffer the payload (#1957).
    #[tokio::test]
    async fn upgrade_refuses_an_oversized_frame_before_buffering_it() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let hub = WsHub::new(EventBus::<Tick>::new(4)).max_message_bytes(1024);
        let app = axum::Router::new().route(
            "/ws",
            axum::routing::get(
                move |ws: axum::extract::WebSocketUpgrade, headers: axum::http::HeaderMap| {
                    let hub = hub.clone();
                    async move { hub.upgrade(ws, Shutdown::default(), &headers) }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            tcp.read_exact(&mut b).await.unwrap();
            head.push(b[0]);
        }
        assert!(
            head.starts_with(b"HTTP/1.1 101"),
            "{}",
            String::from_utf8_lossy(&head)
        );
        // Masked binary frame header claiming a 2 MiB payload; no payload follows.
        let mut frame = vec![0x82, 0x80 | 127];
        frame.extend_from_slice(&(2u64 * 1024 * 1024).to_be_bytes());
        frame.extend_from_slice(&[1, 2, 3, 4]);
        tcp.write_all(&frame).await.unwrap();

        let mut sink = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(3), tcp.read_to_end(&mut sink)).await;
        assert!(
            closed.is_ok(),
            "the server kept waiting for the oversized payload"
        );
    }

    /// A message over `max_message_bytes` gets Close 1009 (too big), not a
    /// dropped connection: one frame past the cap, a message whose frames
    /// add up past it, and, with no reader cap, a message read in full.
    #[tokio::test]
    async fn an_oversized_message_gets_close_1009() {
        use tokio::io::AsyncWriteExt as _;
        let capped = WsHub::new(EventBus::<String>::new(4)).max_message_bytes(1024);
        // One masked frame announcing 2 KiB; no payload follows.
        let mut big_frame = vec![0x82, 0x80 | 126];
        big_frame.extend_from_slice(&2048u16.to_be_bytes());
        big_frame.extend_from_slice(&[1, 2, 3, 4]);
        // Two 600-byte fragments: each under the frame cap, together over.
        let fragments = [masked(0x02, &[b'a'; 600]), masked(0x80, &[b'a'; 600])].concat();
        for bytes in [big_frame, fragments] {
            let mut tcp = open(capped.clone()).await;
            tcp.write_all(&bytes).await.unwrap();
            assert_eq!(close_code(&mut tcp).await, Some(close_code::SIZE));
        }

        // A bare `on_upgrade` reads the message, then the handler checks it.
        let uncapped = WsHub::new(EventBus::<String>::new(4)).max_message_bytes(16);
        let app =
            axum::Router::new().route(
                "/ws",
                axum::routing::get(move |ws: axum::extract::WebSocketUpgrade| {
                    let hub = uncapped.clone();
                    async move {
                        ws.on_upgrade(move |socket| ws_handler(socket, hub, Shutdown::default()))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for opcode in [0x81, 0x82] {
            let (head, mut tcp) = handshake(addr).await;
            assert!(head.starts_with(b"HTTP/1.1 101"));
            tcp.write_all(&masked(opcode, &[b'a'; 32])).await.unwrap();
            assert_eq!(close_code(&mut tcp).await, Some(close_code::SIZE));
        }
    }

    /// A client frame: `first` (FIN + opcode) and `payload` under a zero mask.
    fn masked(first: u8, payload: &[u8]) -> Vec<u8> {
        let len = u16::try_from(payload.len()).unwrap();
        let mut frame = vec![first, 0x80 | 126];
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&[0, 0, 0, 0]);
        frame.extend_from_slice(payload);
        frame
    }

    /// The code of the Close frame the server sends first; `None` when the
    /// connection ends without one or the frame has no code.
    async fn close_code(tcp: &mut tokio::net::TcpStream) -> Option<u16> {
        use tokio::io::AsyncReadExt as _;
        let mut got = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(3), tcp.read_to_end(&mut got)).await;
        assert!(read.is_ok(), "the server kept the socket open");
        match got.as_slice() {
            [0x88, len, hi, lo, ..] if *len >= 2 => Some(u16::from_be_bytes([*hi, *lo])),
            _ => None,
        }
    }

    /// Serve `hub` on a loopback port and finish the client handshake.
    async fn open(hub: WsHub<String>) -> tokio::net::TcpStream {
        let (head, tcp) = handshake(serve(hub).await).await;
        assert!(head.starts_with(b"HTTP/1.1 101"));
        tcp
    }

    /// Serve `hub` at `/ws` on a loopback port.
    async fn serve(hub: WsHub<String>) -> std::net::SocketAddr {
        serve_on(
            hub,
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        )
    }

    /// [`serve`] on `listener`.
    fn serve_on(hub: WsHub<String>, listener: tokio::net::TcpListener) -> std::net::SocketAddr {
        let app = axum::Router::new().route(
            "/ws",
            axum::routing::get(
                move |ws: axum::extract::WebSocketUpgrade, headers: axum::http::HeaderMap| {
                    let hub = hub.clone();
                    async move { hub.upgrade(ws, Shutdown::default(), &headers) }
                },
            ),
        );
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    /// Past `max_connections` an upgrade is a 503; a closed socket frees its slot.
    #[tokio::test]
    async fn sockets_past_the_cap_are_refused() {
        let addr = serve(WsHub::new(EventBus::<String>::new(4)).max_connections(1)).await;
        let (head, first) = handshake(addr).await;
        assert!(head.starts_with(b"HTTP/1.1 101"));
        let (head, _) = handshake(addr).await;
        assert!(
            head.starts_with(b"HTTP/1.1 503"),
            "{}",
            String::from_utf8_lossy(&head)
        );
        drop(first);
        let mut freed = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if handshake(addr).await.0.starts_with(b"HTTP/1.1 101") {
                freed = true;
                break;
            }
        }
        assert!(freed, "the slot never came back");

        let open_hub = serve(WsHub::new(EventBus::<String>::new(4))).await;
        let (a, _ka) = handshake(open_hub).await;
        let (b, _kb) = handshake(open_hub).await;
        assert!(a.starts_with(b"HTTP/1.1 101") && b.starts_with(b"HTTP/1.1 101"));
    }

    /// Send the upgrade request; the response head and the socket.
    async fn handshake(addr: std::net::SocketAddr) -> (Vec<u8>, tokio::net::TcpStream) {
        handshake_with(addr, "").await
    }

    /// [`handshake`] with `extra` header lines (each ending in CRLF).
    async fn handshake_with(
        addr: std::net::SocketAddr,
        extra: &str,
    ) -> (Vec<u8>, tokio::net::TcpStream) {
        handshake_on(tokio::net::TcpStream::connect(addr).await.unwrap(), extra).await
    }

    /// [`handshake_with`] over an already connected `tcp`.
    async fn handshake_on(
        mut tcp: tokio::net::TcpStream,
        extra: &str,
    ) -> (Vec<u8>, tokio::net::TcpStream) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{extra}\r\n"
        );
        tcp.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            tcp.read_exact(&mut b).await.unwrap();
            head.push(b[0]);
        }
        (head, tcp)
    }

    /// A handshake from another origin is a 403; the host's own, a trusted one and
    /// a client with no `Origin` get through.
    #[tokio::test]
    async fn a_cross_origin_handshake_is_refused() {
        let addr = serve(
            WsHub::new(EventBus::<String>::new(4)).trusted_origins(["https://*.trusted.test"]),
        )
        .await;
        for (origin, ok) in [
            (Some("https://evil.test"), false),
            (Some("null"), false),
            (Some("https://sibling.example.test"), false),
            (Some("http://x"), true),
            (Some("https://a.trusted.test"), true),
            (None, true),
        ] {
            let extra = origin.map_or(String::new(), |o| format!("Origin: {o}\r\n"));
            let (head, _tcp) = handshake_with(addr, &extra).await;
            let want: &[u8] = if ok { b"HTTP/1.1 101" } else { b"HTTP/1.1 403" };
            assert!(
                head.starts_with(want),
                "{origin:?}: {}",
                String::from_utf8_lossy(&head)
            );
        }
    }

    /// `Duration::MAX` as the keepalive must not panic the connection task.
    #[tokio::test]
    async fn a_huge_keepalive_does_not_kill_the_socket() {
        use tokio::io::AsyncReadExt as _;
        let hub = WsHub::new(EventBus::<String>::new(4)).keepalive(Duration::MAX);
        let mut tcp = open(hub.clone()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(hub.broadcast("hi".into()), 1, "the connection task died");
        let mut h = [0u8; 2];
        tokio::time::timeout(Duration::from_secs(3), tcp.read_exact(&mut h))
            .await
            .expect("no frame")
            .unwrap();
        assert_eq!(h[0], 0x81, "a text frame");
    }

    /// A peer that never answers a ping is closed, not kept forever.
    #[tokio::test]
    async fn a_silent_peer_is_closed() {
        use tokio::io::AsyncReadExt as _;
        let hub = WsHub::new(EventBus::<String>::new(4)).keepalive(Duration::from_millis(100));
        let mut tcp = open(hub).await;
        let mut sink = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(3), tcp.read_to_end(&mut sink)).await;
        assert!(closed.is_ok(), "a peer that never pongs was kept open");
    }

    /// Steady traffic does not push the ping back forever.
    #[tokio::test]
    async fn a_busy_socket_is_still_pinged() {
        use tokio::io::AsyncReadExt as _;
        let hub = WsHub::new(EventBus::<String>::new(64)).keepalive(Duration::from_millis(150));
        let mut tcp = open(hub.clone()).await;
        let ticker = tokio::spawn(async move {
            loop {
                hub.broadcast("x".into());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let pinged = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let mut h = [0u8; 2];
                tcp.read_exact(&mut h).await.unwrap();
                let mut body = vec![0u8; usize::from(h[1] & 0x7f)];
                tcp.read_exact(&mut body).await.unwrap();
                if h[0] & 0x0f == 0x9 {
                    return;
                }
            }
        })
        .await;
        ticker.abort();
        assert!(pinged.is_ok(), "no ping while messages flowed");
    }

    /// A peer that keeps talking but stops reading is dropped once a send stalls.
    #[tokio::test]
    async fn a_peer_that_stops_reading_is_dropped() {
        use tokio::io::AsyncWriteExt as _;
        let hub = WsHub::new(EventBus::<String>::new(4)).keepalive(Duration::from_millis(200));
        let tcp = open(hub.clone()).await;
        let (_read, mut write) = tcp.into_split();
        // Masked empty pings keep the peer "alive" without reading anything.
        let talker = tokio::spawn(async move {
            while write.write_all(&[0x89, 0x80, 1, 2, 3, 4]).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        while hub.receiver_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let big = "y".repeat(64 * 1024);
        // The send floor is 10 s, so allow well past it.
        let dropped = tokio::time::timeout(Duration::from_secs(30), async {
            while hub.receiver_count() > 0 {
                hub.broadcast(big.clone());
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await;
        talker.abort();
        assert!(dropped.is_ok(), "a stalled send held the connection");
    }

    /// A short keepalive does not shorten the send timeout: a reader that
    /// pauses longer than keepalive but under the floor stays connected.
    #[tokio::test]
    async fn a_short_keepalive_keeps_a_slow_reader() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let hub = WsHub::new(EventBus::<String>::new(4)).keepalive(Duration::from_millis(100));
        let tcp = open(hub.clone()).await;
        let (mut read, mut write) = tcp.into_split();
        let talker = tokio::spawn(async move {
            while write.write_all(&[0x89, 0x80, 1, 2, 3, 4]).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        while hub.receiver_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Fill the socket buffers, then stall reading for 1.5 s.
        let big = "y".repeat(64 * 1024);
        let stall_until = tokio::time::Instant::now() + Duration::from_millis(1500);
        while tokio::time::Instant::now() < stall_until {
            hub.broadcast(big.clone());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let drain = tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            while read.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let alive = hub.receiver_count();
        talker.abort();
        drain.abort();
        assert_eq!(
            alive, 1,
            "a slow reader was dropped at the keepalive interval"
        );
    }

    /// A pong that queued while a send was blocked counts, even when the
    /// keepalive tick is overdue at the same time. Many runs, since the
    /// race is a coin flip per run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pong_queued_behind_a_blocked_send_beats_an_overdue_tick() {
        let runs: Vec<_> = (0..16)
            .map(|_| tokio::spawn(pong_behind_blocked_send()))
            .collect();
        let mut dropped = 0;
        for run in runs {
            if !run.await.unwrap() {
                dropped += 1;
            }
        }
        assert_eq!(dropped, 0, "{dropped}/16 peers dropped despite a pong");
    }

    /// One server frame: its opcode and payload; `None` once the socket closes.
    async fn read_frame(read: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<(u8, Vec<u8>)> {
        use tokio::io::AsyncReadExt as _;
        let mut h = [0u8; 2];
        read.read_exact(&mut h).await.ok()?;
        let len = match h[1] & 0x7f {
            126 => usize::from(read.read_u16().await.ok()?),
            127 => usize::try_from(read.read_u64().await.ok()?).ok()?,
            n => usize::from(n),
        };
        let mut body = vec![0u8; len];
        read.read_exact(&mut body).await.ok()?;
        Some((h[0] & 0x0f, body))
    }

    /// One run: `true` if the connection survived.
    async fn pong_behind_blocked_send() -> bool {
        use tokio::io::AsyncWriteExt as _;
        const PONG: [u8; 6] = [0x8A, 0x80, 1, 2, 3, 4];
        const PING: u8 = 0x9;
        let keepalive = Duration::from_millis(600);
        let hub = WsHub::new(EventBus::<String>::new(64)).keepalive(keepalive);
        // Small fixed buffers on both ends (accepted sockets inherit the listener's):
        // a short flood blocks the send, and 16 runs stay light enough for a 2-CPU runner.
        let small = || {
            let s = tokio::net::TcpSocket::new_v4().unwrap();
            s.set_send_buffer_size(16 * 1024).unwrap();
            s.set_recv_buffer_size(16 * 1024).unwrap();
            s
        };
        let listener = small();
        listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = serve_on(hub.clone(), listener.listen(16).unwrap());
        let (head, tcp) = handshake_on(small().connect(addr).await.unwrap(), "").await;
        assert!(head.starts_with(b"HTTP/1.1 101"));
        let (mut read, mut write) = tcp.into_split();
        // Wait for the first ping: the server now awaits a reply.
        while read_frame(&mut read).await.expect("the first ping").0 != PING {}
        let pinged = tokio::time::Instant::now();
        // Block the server in a send, then queue the pong behind it; sent at once,
        // the server could read it between its first sends and skip the race.
        // 1.9 MiB, far past the small buffers; under the bus's 64.
        let big = "y".repeat(32 * 1024);
        for _ in 0..60 {
            hub.broadcast(big.clone());
        }
        tokio::time::sleep_until(pinged + keepalive / 2).await;
        write.write_all(&PONG).await.unwrap();
        // The next tick is due one keepalive after the ping; a longer wait only
        // makes it more overdue, so a slow runner cannot undo the setup.
        tokio::time::sleep_until(pinged + keepalive * 2).await;
        // Drain, answering each ping at once so only the race can close the socket.
        let alive = hub.clone();
        let pings = tokio::time::timeout(Duration::from_secs(30), async move {
            let mut pings = 0;
            while pings < 3 {
                let (opcode, _) = read_frame(&mut read).await?;
                if opcode == PING {
                    write.write_all(&PONG).await.ok()?;
                    pings += 1;
                }
            }
            // Checked before the halves drop and close the socket.
            Some(alive.receiver_count() == 1)
        })
        .await;
        matches!(pings, Ok(Some(true)))
    }

    #[test]
    fn send_timeout_has_a_floor() {
        assert_eq!(send_timeout(Duration::from_secs(1)), SEND_TIMEOUT_FLOOR);
        assert_eq!(
            send_timeout(Duration::from_secs(60)),
            Duration::from_secs(60)
        );
    }

    #[tokio::test]
    async fn hub_broadcast_returns_zero_when_no_clients() {
        let bus: EventBus<Tick> = EventBus::new(10);
        let hub = WsHub::new(bus);
        assert_eq!(hub.broadcast(Tick { value: 1 }), 0);
        assert_eq!(hub.receiver_count(), 0);
    }

    #[tokio::test]
    async fn hub_broadcast_reaches_subscribers() {
        let bus: EventBus<Tick> = EventBus::new(10);
        let hub = WsHub::new(bus);
        let mut rx = hub.bus().subscribe();
        let n = hub.broadcast(Tick { value: 99 });
        assert_eq!(n, 1, "should reach 1 subscriber");
        let event = rx.recv().await.unwrap();
        assert_eq!(event, Tick { value: 99 });
    }

    #[tokio::test]
    async fn hub_clone_shares_bus() {
        let bus: EventBus<Tick> = EventBus::new(10);
        let hub = WsHub::new(bus);
        let cloned = hub.clone();
        let mut rx = hub.bus().subscribe();
        cloned.broadcast(Tick { value: 7 });
        assert_eq!(rx.recv().await.unwrap().value, 7);
    }

    #[tokio::test]
    async fn config_defaults() {
        let cfg = WsConfig::default();
        assert_eq!(cfg.keepalive, Duration::from_secs(30));
        assert!(cfg.on_message.is_none());
        assert_eq!(cfg.max_message_bytes, 1024 * 1024);
    }

    #[tokio::test]
    async fn keepalive_builder_overrides() {
        let bus: EventBus<Tick> = EventBus::new(10);
        let hub = WsHub::new(bus).keepalive(Duration::from_secs(5));
        assert_eq!(hub.config.keepalive, Duration::from_secs(5));
    }

    #[tokio::test]
    async fn on_message_builder_sets_handler() {
        fn echo(s: &str) -> Option<String> {
            Some(s.to_owned())
        }
        let bus: EventBus<Tick> = EventBus::new(10);
        let hub = WsHub::new(bus).on_message(echo);
        assert!(hub.config.on_message.is_some());
        // Verify the function pointer round-trips.
        let h = hub.config.on_message.unwrap();
        assert_eq!(h("hi").as_deref(), Some("hi"));
    }

    #[tokio::test]
    async fn max_message_bytes_builder_sets_limit() {
        let bus: EventBus<Tick> = EventBus::new(10);
        let hub = WsHub::new(bus).max_message_bytes(2048);
        assert_eq!(hub.config.max_message_bytes, 2048);
    }

    #[tokio::test]
    async fn lagged_subscriber_sees_lagged_error() {
        // The lag behaviour the handler relies on.
        let bus: EventBus<Tick> = EventBus::new(2);
        let mut rx = bus.subscribe();
        // Fill past capacity so the subscriber lags.
        for i in 0..10 {
            bus.send(Tick { value: i });
        }
        match rx.recv().await {
            Err(RecvError::Lagged(n)) => assert!(n > 0),
            other => panic!("expected Lagged, got {other:?}"),
        }
    }
}
