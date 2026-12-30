//! Reading a body up to a cap, keeping the rest of it for later.

use axum::body::{to_bytes, Body, Bytes};
use axum::response::{IntoResponse, Response};

use crate::http::api_errors::{ApiError, ErrorCode};

/// Read a body up to `cap`. `Ok(Err(body))` gives back the whole body when it is larger.
pub(crate) async fn collect_capped(
    mut body: Body,
    cap: usize,
) -> Result<Result<Bytes, Body>, axum::Error> {
    use http_body_util::BodyExt;
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame?.into_data() else {
            continue;
        };
        if buf.len() + data.len() > cap {
            // Hand the crossing frame on as is; copying it would double a big body.
            let rest = Body::new(Prefixed {
                head: Some(data),
                rest: body,
            });
            if buf.is_empty() {
                return Ok(Err(rest));
            }
            return Ok(Err(Body::new(Prefixed {
                head: Some(Bytes::from(buf)),
                rest,
            })));
        }
        buf.extend_from_slice(&data);
    }
    Ok(Ok(Bytes::from(buf)))
}

/// The bytes already read, then the rest of the stream.
pub(crate) struct Prefixed {
    pub(crate) head: Option<Bytes>,
    pub(crate) rest: Body,
}

impl http_body::Body for Prefixed {
    type Data = Bytes;
    // Unwrapped once: axum finds a length error (413) only two wraps deep.
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, axum::BoxError>>> {
        if let Some(head) = self.head.take() {
            return std::task::Poll::Ready(Some(Ok(http_body::Frame::data(head))));
        }
        std::pin::Pin::new(&mut self.rest)
            .poll_frame(cx)
            .map_err(axum::Error::into_inner)
    }
}

/// Read `body` whole, or the answer to send instead: `413` past `cap`, `400`
/// when the stream broke.
#[cfg_attr(not(any(feature = "admin", feature = "hmac-auth")), allow(dead_code))]
pub(crate) async fn read_or_refuse(body: Body, cap: usize) -> Result<Bytes, Response> {
    to_bytes(body, cap).await.map_err(|e| {
        if over_cap(&e) {
            return too_large();
        }
        ApiError::bad_request("request body could not be read").into_response()
    })
}

/// The `413` of [`read_or_refuse`], for a body that says its size up front.
#[cfg_attr(not(any(feature = "admin", feature = "hmac-auth")), allow(dead_code))]
pub(crate) fn too_large() -> Response {
    ApiError::from_code(ErrorCode::PayloadTooLarge, "request body too large").into_response()
}

/// Whether a body read failed on a size cap, not on the stream.
#[cfg_attr(
    not(any(feature = "admin", feature = "csrf", feature = "hmac-auth")),
    allow(dead_code)
)]
pub(crate) fn over_cap(e: &axum::Error) -> bool {
    let mut err: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(e) = err {
        if e.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        err = e.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame over the cap goes back as the same bytes, not a copy.
    #[tokio::test]
    async fn capped_collect_passes_the_crossing_frame_on_uncopied() {
        use http_body_util::BodyExt as _;
        let big = Bytes::from(vec![7u8; 2 << 20]);
        let ptr = big.as_ptr();
        let Ok(Err(mut back)) = collect_capped(Body::from(big), 1 << 20).await else {
            panic!("over the cap");
        };
        let frame = back.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!((frame.as_ptr(), frame.len()), (ptr, 2 << 20));
        assert!(back.frame().await.is_none());
    }
}
