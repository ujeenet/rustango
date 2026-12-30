//! Response compression middleware: gzip and deflate.
//!
//! A 2xx body is compressed only if all of these hold:
//! 1. `Accept-Encoding` lists an encoding we support.
//! 2. The body is at least `min_size_bytes` (default 1 KiB).
//! 3. The response has no `Content-Encoding` yet.
//! 4. The content type is not already-compressed binary (image, video,
//!    audio, zip, octet-stream, and so on).
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::compression::{CompressionLayer, CompressionRouterExt};
//!
//! let app = axum::Router::new()
//!     .route("/api/posts", axum::routing::get(list_posts))
//!     .compression(CompressionLayer::default());
//! ```
//!
//! Install [`crate::middleware::etag::EtagLayer`] first (closer to your handlers) so
//! the hash covers the uncompressed body. Otherwise it changes whenever
//! the compressor's output shifts.
//!
//! ## Security
//!
//! Compressing a response that mixes a secret (CSRF token, session id)
//! with attacker-controlled text leaks the secret through body size:
//! the BREACH/CRIME attack. Skip this layer on such responses, or send
//! `Cache-Control: no-transform`.
//!
//! ## Not compressed
//!
//! - `Cache-Control: no-transform` responses.
//! - SSE (`text/event-stream`) — the compressor buffers, which breaks
//!   live streaming.
//! - Bodies over `max_body_bytes`, since we buffer the whole body.
//! - Bodies with no known size (streams), and `206 Partial Content`.

use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use axum::body::{Body, HttpBody as _};
use axum::http::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG,
};
use axum::http::{HeaderValue, Request, Response, StatusCode};
use axum::Router;
use flate2::write::{GzEncoder, ZlibEncoder};
use flate2::{Compress, Compression, Crc, FlushCompress, Status};

use crate::http::body::collect_capped;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Encoding {
    Gzip,
    Deflate,
}

impl Encoding {
    fn header_value(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Deflate => "deflate",
        }
    }
}

/// Compression middleware configuration.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CompressionLayer {
    /// Minimum response body size to bother compressing. Default: 1024.
    pub min_size_bytes: usize,
    /// Hard cap on body size we'll buffer to compress. Default: 4 MiB.
    /// Larger responses are passed through uncompressed.
    pub max_body_bytes: usize,
    /// Encodings we'll offer, in preference order. Default: `[Gzip, Deflate]`.
    pub encodings: Vec<Encoding>,
    /// Compression level 0..=9. Default: 4. Higher costs more CPU.
    pub level: u32,
}

with_setters!(CompressionLayer {
    with_min_size_bytes => min_size_bytes: usize,
    with_max_body_bytes => max_body_bytes: usize,
    with_encodings => encodings: Vec<Encoding>,
    with_level => level: u32,
});

impl Default for CompressionLayer {
    fn default() -> Self {
        Self {
            min_size_bytes: 1024,
            max_body_bytes: 4 * 1024 * 1024,
            encodings: vec![Encoding::Gzip, Encoding::Deflate],
            level: 4,
        }
    }
}

impl CompressionLayer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `[server] compression_level`, or `None` when it is not set.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn from_settings(s: &crate::config::ServerSettings) -> Option<Self> {
        s.compression_level.map(|n| Self::new().level(n))
    }

    #[must_use]
    pub fn min_size_bytes(mut self, n: usize) -> Self {
        self.min_size_bytes = n;
        self
    }

    #[must_use]
    pub fn max_body_bytes(mut self, n: usize) -> Self {
        self.max_body_bytes = n;
        self
    }

    #[must_use]
    pub fn level(mut self, level: u32) -> Self {
        self.level = level.min(9);
        self
    }

    #[must_use]
    pub fn encodings(mut self, encodings: Vec<Encoding>) -> Self {
        self.encodings = encodings;
        self
    }
}

/// Adds `.compression(layer)` to `Router`.
pub trait CompressionRouterExt {
    #[must_use]
    fn compression(self, layer: CompressionLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> CompressionRouterExt for Router<S> {
    fn compression(self, layer: CompressionLayer) -> Self {
        self.layer(Compressor::of(&layer))
    }
}

/// [`CompressionLayer`] as a plain copy: axum clones a layer's service per
/// request, and a shared counter there slows every core.
#[derive(Clone, Copy)]
pub(crate) struct Compressor {
    min_size_bytes: usize,
    max_body_bytes: usize,
    level: u32,
    /// In preference order, each at most once.
    encodings: [Option<Encoding>; 2],
}

impl Compressor {
    pub(crate) fn of(layer: &CompressionLayer) -> Self {
        let first = layer.encodings.first().copied();
        let second = layer.encodings.iter().copied().find(|e| Some(*e) != first);
        Self {
            min_size_bytes: layer.min_size_bytes,
            max_body_bytes: layer.max_body_bytes,
            level: layer.level,
            encodings: [first, second],
        }
    }

    /// Whether to compress `response`, from its head and size alone.
    fn wants(&self, response: &Response<Body>) -> bool {
        // A stream (no exact size) passes through live; buffering it would stall it.
        let Some(size) = response.body().size_hint().exact() else {
            return false;
        };
        let headers = response.headers();
        size >= self.min_size_bytes as u64
            && size <= self.max_body_bytes as u64
            && response.status().is_success()
            // A 206's `Content-Range` counts the raw bytes.
            && response.status() != StatusCode::PARTIAL_CONTENT
            && !headers.contains_key(CONTENT_ENCODING)
            && !crate::http::vary::has_directive(response.headers(), "no-transform")
            && !headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(is_uncompressible)
    }
}

impl<S> tower::Layer<S> for Compressor {
    type Service = CompressService<S>;
    fn layer(&self, inner: S) -> Self::Service {
        CompressService {
            inner,
            settings: *self,
        }
    }
}

#[derive(Clone)]
pub(crate) struct CompressService<S> {
    inner: S,
    settings: Compressor,
}

impl<S> tower::Service<Request<Body>> for CompressService<S>
where
    S: tower::Service<Request<Body>, Response = Response<Body>>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = CompressFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let encoding = req
            .headers()
            .get(ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .and_then(|h| pick_encoding(h, self.settings.encodings.iter().copied().flatten()));
        CompressFuture::Handler {
            fut: self.inner.call(req),
            encoding,
            settings: self.settings,
        }
    }
}

pin_project_lite::pin_project! {
    /// Boxes only a response it compresses.
    #[project = CompressProj]
    pub(crate) enum CompressFuture<F> {
        Handler { #[pin] fut: F, encoding: Option<Encoding>, settings: Compressor },
        Packing { work: Pin<Box<dyn Future<Output = Response<Body>> + Send>> },
    }
}

impl<F, E> Future for CompressFuture<F>
where
    F: Future<Output = Result<Response<Body>, E>>,
{
    type Output = Result<Response<Body>, E>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            let work = match self.as_mut().project() {
                CompressProj::Handler {
                    fut,
                    encoding,
                    settings,
                } => {
                    let response = ready!(fut.poll(cx))?;
                    match *encoding {
                        Some(encoding) if settings.wants(&response) => {
                            Box::pin(pack(*settings, encoding, response))
                        }
                        _ => return Poll::Ready(Ok(ensure_vary(response))),
                    }
                }
                CompressProj::Packing { work } => return work.as_mut().poll(cx).map(Ok),
            };
            self.set(Self::Packing { work });
        }
    }
}

/// Compress a response that [`Compressor::wants`] accepted.
async fn pack(cfg: Compressor, encoding: Encoding, response: Response<Body>) -> Response<Body> {
    let (mut parts, body) = response.into_parts();
    let bytes = match collect_capped(body, cfg.max_body_bytes).await {
        Ok(Ok(b)) => b,
        // Bigger than its size hint said: send it all, uncompressed.
        Ok(Err(whole)) => return ensure_vary(Response::from_parts(parts, whole)),
        Err(e) => {
            tracing::error!(target: "rustango::error", error = %e, "response body failed");
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            return ensure_vary(resp);
        }
    };

    let compressed = match encode_off_runtime(encoding, bytes.clone(), cfg.level).await {
        Ok(c) => c,
        Err(_) => {
            // Compressor failed; we still hold the bytes, so send them raw.
            let mut resp = Response::from_parts(parts, Body::from(bytes));
            ensure_vary_in_place(resp.headers_mut());
            return resp;
        }
    };

    parts.headers.insert(
        CONTENT_ENCODING,
        HeaderValue::from_static(encoding.header_value()),
    );
    parts.headers.remove(CONTENT_LENGTH);
    // Byte ranges and a strong ETag name the raw bytes, not this encoding.
    parts.headers.remove(ACCEPT_RANGES);
    if let Some(weak) = parts
        .headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|e| !e.starts_with("W/"))
        .and_then(|e| HeaderValue::from_str(&format!("W/{e}")).ok())
    {
        parts.headers.insert(ETAG, weak);
    }
    ensure_vary_in_place(&mut parts.headers);
    Response::from_parts(parts, Body::from(compressed))
}

/// Gzip raw bytes at zlib's default level (6).
///
/// Takes bytes, not `&str`, so binary payloads work too.
///
/// # Errors
/// Returns `std::io::Error` if the encoder fails, in practice only when
/// the output buffer cannot be allocated.
///
/// ```
/// use rustango::middleware::compression::{compress_string, decompress_string};
/// let original = b"hello world".repeat(100);
/// let compressed = compress_string(&original).unwrap();
/// let restored = decompress_string(&compressed).unwrap();
/// assert_eq!(restored, original);
/// ```
pub fn compress_string(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    encode(Encoding::Gzip, bytes, 6)
}

/// [`compress_string`] with an explicit level `0..=9`: `0` means no
/// compression, `1` is fastest and largest, `9` is slowest and smallest.
///
/// Pick `9` for assets you compress once and serve many times, `1`–`3`
/// on a hot request path, `6` otherwise. Values above `9` are clamped,
/// so out-of-range input never panics.
///
/// ```
/// use rustango::middleware::compression::{compress_string_with_level, decompress_string};
/// let payload = b"hello world".repeat(100);
/// let fast = compress_string_with_level(&payload, 1)?;
/// let best = compress_string_with_level(&payload, 9)?;
/// // Level 9 should be at least as small as level 1.
/// assert!(best.len() <= fast.len());
/// // Both decompress to the original.
/// assert_eq!(decompress_string(&fast)?, payload);
/// assert_eq!(decompress_string(&best)?, payload);
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
/// As [`compress_string`].
pub fn compress_string_with_level(bytes: &[u8], level: u32) -> std::io::Result<Vec<u8>> {
    encode(Encoding::Gzip, bytes, level.min(9))
}

/// Gunzip a buffer. The inverse of [`compress_string`].
///
/// # Errors
/// Returns `std::io::Error` for malformed gzip input: a truncated
/// stream, bad magic bytes, or a checksum mismatch.
pub fn decompress_string(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    use flate2::read::GzDecoder;
    use std::io::Read as _;
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::with_capacity(bytes.len() * 2);
    decoder.read_to_end(&mut out)?;
    Ok(out)
}

/// Bodies from this size compress on the blocking pool, not the async worker.
const BLOCKING_THRESHOLD: usize = 64 * 1024;

async fn encode_off_runtime(
    enc: Encoding,
    bytes: axum::body::Bytes,
    level: u32,
) -> std::io::Result<Vec<u8>> {
    if matches!(enc, Encoding::Gzip) && bytes.len() < BLOCKING_THRESHOLD {
        return gzip_reused(&bytes, level);
    }
    off_runtime(bytes, move |b| encode(enc, b, level)).await
}

/// Run `f` on `bytes`, on the blocking pool from [`BLOCKING_THRESHOLD`] up.
async fn off_runtime<F>(bytes: axum::body::Bytes, f: F) -> std::io::Result<Vec<u8>>
where
    F: FnOnce(&[u8]) -> std::io::Result<Vec<u8>> + Send + 'static,
{
    if bytes.len() < BLOCKING_THRESHOLD {
        return f(&bytes);
    }
    tokio::task::spawn_blocking(move || f(&bytes))
        .await
        .map_err(std::io::Error::other)?
}

/// [`encode`] to gzip with this thread's compressor. Its state is about
/// 300 KB, so making a new one costs more than compressing a small body. Not
/// for the blocking pool, whose many threads would each keep one.
fn gzip_reused(bytes: &[u8], level: u32) -> std::io::Result<Vec<u8>> {
    thread_local! {
        static LAST: std::cell::RefCell<Option<(u32, Compress)>> =
            const { std::cell::RefCell::new(None) };
    }
    /// Deflate, no optional fields, no time, unknown system.
    const HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];

    LAST.with_borrow_mut(|last| {
        let deflate = match last {
            Some((had, deflate)) if *had == level => {
                deflate.reset();
                deflate
            }
            _ => {
                &mut last
                    .insert((level, Compress::new(Compression::new(level), false)))
                    .1
            }
        };
        let mut out = Vec::with_capacity(bytes.len() / 2 + 64);
        out.extend_from_slice(&HEADER);
        let mut rest = bytes;
        loop {
            let before = deflate.total_in();
            let status = deflate.compress_vec(rest, &mut out, FlushCompress::Finish)?;
            // Fits: the body is under `BLOCKING_THRESHOLD`.
            rest = &rest[(deflate.total_in() - before) as usize..];
            if status == Status::StreamEnd {
                break;
            }
            out.reserve(rest.len() / 2 + 64);
        }
        let mut crc = Crc::new();
        crc.update(bytes);
        out.extend_from_slice(&crc.sum().to_le_bytes());
        out.extend_from_slice(&crc.amount().to_le_bytes());
        Ok(out)
    })
}

fn encode(enc: Encoding, bytes: &[u8], level: u32) -> std::io::Result<Vec<u8>> {
    let level = Compression::new(level);
    match enc {
        Encoding::Gzip => {
            let mut e = GzEncoder::new(Vec::with_capacity(bytes.len() / 2), level);
            e.write_all(bytes)?;
            e.finish()
        }
        // HTTP `deflate` is the zlib format (RFC 9110), not raw DEFLATE.
        Encoding::Deflate => {
            let mut e = ZlibEncoder::new(Vec::with_capacity(bytes.len() / 2), level);
            e.write_all(bytes)?;
            e.finish()
        }
    }
}

fn pick_encoding(
    accept_encoding: &str,
    supported: impl IntoIterator<Item = Encoding>,
) -> Option<Encoding> {
    // Pick the first encoding we support whose q > 0. This is not full
    // RFC 7231 q sorting: our own preference order wins.
    let named = |name: &str, accepted: bool| {
        accept_encoding.split(',').any(|raw| {
            let (token, params) = raw.split_once(';').unwrap_or((raw, ""));
            let q = crate::http::qvalue::q_thousandths(params.split(';'));
            (q > 0) == accepted && token.trim().eq_ignore_ascii_case(name)
        })
    };
    let any = named("*", true);
    supported.into_iter().find(|e| {
        if any {
            // `*` covers only the encodings not named with `q=0`.
            !named(e.header_value(), false)
        } else {
            named(e.header_value(), true)
        }
    })
}

fn is_uncompressible(content_type: &str) -> bool {
    let main = content_type
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or(content_type)
        .to_ascii_lowercase();

    // SSE: the compressor buffers, which breaks streaming.
    if main == "text/event-stream" {
        return true;
    }
    // Already-compressed media. JSON, CSS, JS, HTML and text still pass.
    if main.starts_with("image/") {
        // SVG is text; the rest are bitmaps or already compressed.
        return main != "image/svg+xml";
    }
    if main.starts_with("video/") || main.starts_with("audio/") || main.starts_with("font/") {
        return true;
    }
    matches!(
        main.as_str(),
        "application/zip"
            | "application/gzip"
            | "application/x-gzip"
            | "application/x-bzip2"
            | "application/x-7z-compressed"
            | "application/x-rar-compressed"
            | "application/x-xz"
            | "application/x-tar"
            | "application/octet-stream"
            | "application/pdf"
            | "application/wasm"
            | "application/vnd.ms-excel"
            | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
    )
}

fn ensure_vary(mut response: Response<Body>) -> Response<Body> {
    ensure_vary_in_place(response.headers_mut());
    response
}

fn ensure_vary_in_place(headers: &mut axum::http::HeaderMap) {
    // Vary on Accept-Encoding so caches keep compressed and
    // uncompressed responses apart.
    crate::http::vary::add_vary(headers, "Accept-Encoding");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::header::{CACHE_CONTROL, VARY};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use flate2::read::{GzDecoder, ZlibDecoder};
    use std::io::Read;
    use tower::ServiceExt;

    fn big_json_app() -> Router {
        Router::new()
            .route(
                "/big",
                get(|| async {
                    // 2 KiB of repetitive JSON: over min_size and easy to shrink.
                    let body =
                        serde_json::to_string(&(0..200).map(|i| ("k", i)).collect::<Vec<_>>())
                            .unwrap();
                    ([(CONTENT_TYPE, "application/json")], body).into_response()
                }),
            )
            .compression(CompressionLayer::default())
    }

    fn small_app() -> Router {
        Router::new()
            .route(
                "/sm",
                get(|| async { ([(CONTENT_TYPE, "text/plain")], "tiny").into_response() }),
            )
            .compression(CompressionLayer::default())
    }

    fn binary_app() -> Router {
        Router::new()
            .route(
                "/img",
                get(|| async {
                    let body = vec![0u8; 4096];
                    ([(CONTENT_TYPE, "image/png")], body).into_response()
                }),
            )
            .compression(CompressionLayer::default())
    }

    async fn req(app: Router, accept: Option<&str>, path: &str) -> Response<Body> {
        let mut b = axum::http::Request::builder().uri(path);
        if let Some(a) = accept {
            b = b.header(ACCEPT_ENCODING, a);
        }
        app.oneshot(b.body(Body::empty()).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn compresses_when_client_accepts_gzip() {
        let resp = req(big_json_app(), Some("gzip"), "/big").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let mut decoder = GzDecoder::new(&bytes[..]);
        let mut decoded = String::new();
        decoder.read_to_string(&mut decoded).unwrap();
        assert!(decoded.contains("\"k\""));
    }

    #[tokio::test]
    async fn picks_deflate_when_only_deflate_accepted() {
        let resp = req(big_json_app(), Some("deflate"), "/big").await;
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "deflate");
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        // HTTP `deflate` is the zlib format (RFC 9110), not raw DEFLATE.
        let mut decoder = ZlibDecoder::new(&bytes[..]);
        let mut decoded = String::new();
        decoder.read_to_string(&mut decoded).unwrap();
        assert!(decoded.contains("\"k\""));
    }

    #[tokio::test]
    async fn server_preference_wins_on_equal_q() {
        // Both supported; the default order prefers gzip.
        let resp = req(big_json_app(), Some("deflate, gzip"), "/big").await;
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
    }

    #[tokio::test]
    async fn the_layers_order_and_exact_minimum_size_count() {
        let app = |encodings: Vec<Encoding>, min: usize| {
            Router::new()
                .route("/", get(|| async { "x".repeat(100) }))
                .compression(
                    CompressionLayer::new()
                        .encodings(encodings)
                        .min_size_bytes(min),
                )
        };
        let (gz, de) = (Encoding::Gzip, Encoding::Deflate);
        for (encodings, min, want) in [
            (vec![de, gz], 100, Some("deflate")),
            (vec![gz, gz, de], 100, Some("gzip")),
            (vec![de], 100, Some("deflate")),
            (vec![], 100, None),
            (vec![gz], 101, None),
        ] {
            let resp = req(app(encodings, min), Some("gzip, deflate"), "/").await;
            let got = resp.headers().get(CONTENT_ENCODING);
            assert_eq!(got.map(|v| v.to_str().unwrap()), want);
        }
        // A repeated encoding still leaves room for the second one.
        let resp = req(app(vec![gz, gz, de], 1), Some("deflate"), "/").await;
        assert_eq!(resp.headers()[CONTENT_ENCODING], "deflate");
    }

    #[tokio::test]
    async fn star_accept_picks_first_supported() {
        let resp = req(big_json_app(), Some("*"), "/big").await;
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
    }

    #[tokio::test]
    async fn skips_when_no_accept_encoding() {
        let resp = req(big_json_app(), None, "/big").await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn skips_when_unsupported_encoding_only() {
        let resp = req(big_json_app(), Some("br, zstd"), "/big").await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn skips_when_q_zero() {
        let resp = req(big_json_app(), Some("gzip;q=0, deflate;q=0"), "/big").await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn skips_when_response_below_min_size() {
        let resp = req(small_app(), Some("gzip"), "/sm").await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn skips_already_compressed_content_type() {
        let resp = req(binary_app(), Some("gzip"), "/img").await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    /// The opt-out counts on a second `Cache-Control` line too.
    #[tokio::test]
    async fn no_transform_on_a_second_line_is_honoured() {
        let app = Router::new()
            .route(
                "/x",
                get(|| async {
                    let lines = [(CACHE_CONTROL, "private"), (CACHE_CONTROL, "no-transform")];
                    (axum::response::AppendHeaders(lines), "x".repeat(2048))
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/x").await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn skips_when_no_transform_set() {
        let app = Router::new()
            .route(
                "/x",
                get(|| async {
                    let body = "x".repeat(2048);
                    (
                        [
                            (CONTENT_TYPE, "text/plain"),
                            (CACHE_CONTROL, "public, no-transform"),
                        ],
                        body,
                    )
                        .into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/x").await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn vary_header_is_set_even_when_skipping() {
        let resp = req(big_json_app(), None, "/big").await;
        let vary = resp.headers().get(VARY).unwrap().to_str().unwrap();
        assert!(vary.to_ascii_lowercase().contains("accept-encoding"));
    }

    #[tokio::test]
    async fn vary_appended_to_existing_vary() {
        let app = Router::new()
            .route(
                "/v",
                get(|| async {
                    let body = "x".repeat(2048);
                    ([(CONTENT_TYPE, "text/plain"), (VARY, "Origin")], body).into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/v").await;
        let vary = resp.headers().get(VARY).unwrap().to_str().unwrap();
        let lower = vary.to_ascii_lowercase();
        assert!(lower.contains("origin"));
        assert!(lower.contains("accept-encoding"));
    }

    #[tokio::test]
    async fn skips_when_already_encoded() {
        let app = Router::new()
            .route(
                "/pre",
                get(|| async {
                    let body = vec![0u8; 4096];
                    (
                        [
                            (CONTENT_TYPE, "application/octet-stream"),
                            (CONTENT_ENCODING, "br"),
                        ],
                        body,
                    )
                        .into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/pre").await;
        // The original encoding stays; no double compression.
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "br");
    }

    #[tokio::test]
    async fn skips_non_2xx_responses() {
        let app = Router::new()
            .route(
                "/err",
                get(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        [(CONTENT_TYPE, "text/plain")],
                        "x".repeat(2048),
                    )
                        .into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/err").await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn svg_is_compressed_despite_image_prefix() {
        let app = Router::new()
            .route(
                "/svg",
                get(|| async {
                    let body = format!("<svg>{}</svg>", "x".repeat(2048));
                    ([(CONTENT_TYPE, "image/svg+xml")], body).into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/svg").await;
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
    }

    #[tokio::test]
    async fn sse_streams_are_skipped() {
        let app = Router::new()
            .route(
                "/sse",
                get(|| async {
                    let body = "data: x\n\n".repeat(300);
                    ([(CONTENT_TYPE, "text/event-stream")], body).into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/sse").await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    #[test]
    fn pick_encoding_respects_q_zero() {
        let supported = [Encoding::Gzip, Encoding::Deflate];
        assert_eq!(
            pick_encoding("gzip;q=0, deflate", supported),
            Some(Encoding::Deflate)
        );
        assert_eq!(pick_encoding("gzip;q=0", supported), None);
        assert_eq!(pick_encoding("gzip; Q=0", supported), None);
    }

    #[test]
    fn pick_encoding_handles_star() {
        let supported = [Encoding::Gzip, Encoding::Deflate];
        assert_eq!(pick_encoding("*", supported), Some(Encoding::Gzip));
    }

    #[test]
    fn star_skips_an_encoding_refused_with_q_zero() {
        let supported = [Encoding::Gzip, Encoding::Deflate];
        assert_eq!(
            pick_encoding("gzip;q=0, *", supported),
            Some(Encoding::Deflate)
        );
        assert_eq!(pick_encoding("gzip;q=0, deflate;q=0, *", supported), None);
    }

    /// Never an empty `200`: a body over the cap or with no known size passes through.
    #[tokio::test]
    async fn large_and_streaming_bodies_pass_through_whole() {
        let big = "x".repeat(64 * 1024);
        let app = Router::new()
            .route(
                "/big",
                get({
                    let big = big.clone();
                    move || async move { ([(CONTENT_TYPE, "text/plain")], big).into_response() }
                }),
            )
            .route(
                "/stream",
                get(|| async {
                    // No size hint: a stream.
                    let body = Body::new(crate::http::body::Prefixed {
                        head: Some("y".repeat(32 * 1024).into()),
                        rest: Body::from("y".repeat(32 * 1024)),
                    });
                    ([(CONTENT_TYPE, "application/x-ndjson")], body).into_response()
                }),
            )
            .compression(CompressionLayer::default().max_body_bytes(16 * 1024));
        for (path, ch) in [("/big", 'x'), ("/stream", 'y')] {
            let resp = req(app.clone(), Some("gzip"), path).await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert!(resp.headers().get(CONTENT_ENCODING).is_none(), "{path}");
            let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            assert_eq!(bytes.len(), 64 * 1024, "{path}");
            assert!(bytes.iter().all(|b| *b == ch as u8), "{path}");
        }
    }

    /// A small stream is sent live and whole, not buffered to compress it.
    #[tokio::test]
    async fn a_small_stream_passes_through_uncompressed() {
        let app = Router::new()
            .route(
                "/stream",
                get(|| async {
                    let body = Body::new(crate::http::body::Prefixed {
                        head: Some("y".repeat(2048).into()),
                        rest: Body::from("y".repeat(2048)),
                    });
                    ([(CONTENT_TYPE, "application/x-ndjson")], body).into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/stream").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        assert_eq!(bytes.len(), 4096);
    }

    /// Sized like a small body, then fails mid-read.
    struct Failing;

    impl http_body::Body for Failing {
        type Data = axum::body::Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            std::task::Poll::Ready(Some(Err(std::io::Error::other("upstream reset"))))
        }

        fn size_hint(&self) -> http_body::SizeHint {
            http_body::SizeHint::with_exact(4096)
        }
    }

    /// A body that fails while buffered is a `500`, never an empty `200`.
    #[tokio::test]
    async fn a_failing_body_is_a_500() {
        let app = Router::new()
            .route(
                "/fail",
                get(|| async {
                    ([(CONTENT_TYPE, "text/plain")], Body::new(Failing)).into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/fail").await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// A `206` is left alone: compressing it breaks `Content-Range`.
    #[tokio::test]
    async fn partial_content_is_not_compressed() {
        let app = Router::new()
            .route(
                "/part",
                get(|| async {
                    (
                        StatusCode::PARTIAL_CONTENT,
                        [
                            (CONTENT_TYPE, "text/plain"),
                            (axum::http::header::CONTENT_RANGE, "bytes 0-4095/9000"),
                        ],
                        "z".repeat(4096),
                    )
                        .into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app, Some("gzip"), "/part").await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        assert_eq!(bytes.len(), 4096);
    }

    /// A compressed body can't be resumed by raw byte offset or `If-Range`.
    #[tokio::test]
    async fn compressed_drops_accept_ranges_and_weakens_etag() {
        let app = Router::new()
            .route(
                "/f",
                get(|| async {
                    (
                        [
                            (CONTENT_TYPE, "text/plain"),
                            (ACCEPT_RANGES, "bytes"),
                            (ETAG, "\"abc\""),
                        ],
                        "z".repeat(4096),
                    )
                        .into_response()
                }),
            )
            .compression(CompressionLayer::default());
        let resp = req(app.clone(), Some("gzip"), "/f").await;
        assert_eq!(resp.headers()[CONTENT_ENCODING], "gzip");
        assert!(resp.headers().get(ACCEPT_RANGES).is_none());
        assert_eq!(resp.headers()[ETAG], "W/\"abc\"");
        let raw = req(app, None, "/f").await;
        assert_eq!(raw.headers()[ACCEPT_RANGES], "bytes");
        assert_eq!(raw.headers()[ETAG], "\"abc\"");
    }

    /// A large body is compressed off the runtime thread: the encoder waits
    /// for a task only the (single) runtime thread can run.
    #[tokio::test(flavor = "current_thread")]
    async fn a_large_body_does_not_block_the_runtime() {
        let (tx, rx) = std::sync::mpsc::channel();
        tokio::spawn(async move { tx.send(()).unwrap() });
        let body = axum::body::Bytes::from(vec![b'a'; BLOCKING_THRESHOLD]);
        let out = off_runtime(body, move |b| {
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| std::io::Error::other("the encoder held the runtime thread"))?;
            encode(Encoding::Gzip, b, 6)
        })
        .await;
        assert!(out.is_ok(), "{out:?}");
    }

    #[test]
    fn level_caps_at_9() {
        let layer = CompressionLayer::new().level(99);
        assert_eq!(layer.level, 9);
    }

    // -------- compress_string / decompress_string --------

    #[test]
    fn compress_decompress_round_trip_simple() {
        let original = b"hello world";
        let compressed = compress_string(original).unwrap();
        let restored = decompress_string(&compressed).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn compress_decompress_round_trip_large_repetitive() {
        // gzip should shrink this dramatically.
        let original = b"abcdefghij".repeat(1000);
        let compressed = compress_string(&original).unwrap();
        assert!(
            compressed.len() < original.len() / 10,
            "expected >90% compression on highly redundant input; got {} → {}",
            original.len(),
            compressed.len()
        );
        let restored = decompress_string(&compressed).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn compress_empty_input_round_trips() {
        let compressed = compress_string(b"").unwrap();
        // Empty gzip stream is still a valid stream with a header + trailer.
        assert!(!compressed.is_empty());
        let restored = decompress_string(&compressed).unwrap();
        assert!(restored.is_empty());
    }

    #[test]
    fn compress_output_starts_with_gzip_magic() {
        // RFC 1952 — gzip magic bytes are 0x1f 0x8b.
        let out = compress_string(b"x").unwrap();
        assert!(
            out.len() >= 2,
            "gzip output should have at least header bytes"
        );
        assert_eq!(&out[..2], &[0x1f, 0x8b]);
    }

    #[test]
    fn decompress_rejects_garbage() {
        // Not a gzip stream — should error, not panic.
        let err = decompress_string(b"not actually gzipped bytes here").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn decompress_rejects_truncated_stream() {
        // Compress a buffer then truncate it.
        let full = compress_string(b"the quick brown fox").unwrap();
        let truncated = &full[..full.len() / 2];
        let err = decompress_string(truncated).unwrap_err();
        // InvalidInput (truncated header) or UnexpectedEof (truncated body).
        // Both report the corruption instead of returning partial data.
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::UnexpectedEof
            ),
            "got unexpected error kind: {:?}",
            err.kind()
        );
    }

    #[test]
    fn compress_string_handles_binary_input() {
        // NUL and high bytes prove nothing here assumes UTF-8.
        let original: Vec<u8> = (0u8..=255).collect();
        let compressed = compress_string(&original).unwrap();
        let restored = decompress_string(&compressed).unwrap();
        assert_eq!(restored, original);
    }

    // -------- compress_string_with_level --------

    #[test]
    fn compress_string_with_level_round_trips_at_all_levels() {
        let payload = b"the quick brown fox jumps over the lazy dog".repeat(50);
        for level in [0, 1, 3, 6, 9] {
            let compressed = compress_string_with_level(&payload, level).unwrap();
            let restored = decompress_string(&compressed).unwrap();
            assert_eq!(restored, payload, "round-trip failed at level {level}");
        }
    }

    #[test]
    fn compress_string_with_level_higher_levels_are_at_least_as_small() {
        // Very repetitive input makes the fast-vs-best gap visible.
        let payload = b"a".repeat(10_000);
        let fast = compress_string_with_level(&payload, 1).unwrap();
        let best = compress_string_with_level(&payload, 9).unwrap();
        assert!(
            best.len() <= fast.len(),
            "level 9 ({}) should be ≤ level 1 ({})",
            best.len(),
            fast.len()
        );
    }

    #[test]
    fn compress_string_with_level_clamps_out_of_range() {
        // Levels above 9 should clamp, not panic.
        let payload = b"hello world".to_vec();
        let compressed = compress_string_with_level(&payload, 99).unwrap();
        let restored = decompress_string(&compressed).unwrap();
        assert_eq!(restored, payload);
    }

    #[test]
    fn compress_string_with_level_matches_default_at_level_6() {
        // `compress_string` is level 6, so output must match exactly.
        let payload = b"hello world repeated content".repeat(10);
        let default = compress_string(&payload).unwrap();
        let explicit = compress_string_with_level(&payload, 6).unwrap();
        assert_eq!(default, explicit);
    }

    /// Every body comes back whole, whatever the same compressor did before.
    #[test]
    fn a_reused_compressor_gives_the_same_bytes() {
        let noise: Vec<u8> = (0..60_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let text = b"rustango ".repeat(4000);
        for level in [0, 1, 4, 4, 9] {
            for body in [&noise[..], &text, b"", b"x", &noise[..700]] {
                let packed = gzip_reused(body, level).unwrap();
                let mut back = Vec::new();
                GzDecoder::new(&packed[..]).read_to_end(&mut back).unwrap();
                assert_eq!(back, body, "level {level}, {} bytes", body.len());
                let fresh = encode(Encoding::Gzip, body, level).unwrap();
                // The header differs in its "how hard" hint only.
                assert_eq!(packed[10..], fresh[10..], "level {level}");
            }
        }
    }
}
