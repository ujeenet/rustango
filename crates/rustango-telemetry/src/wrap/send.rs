use reqwest::{Method, Response};
use rustango::http::http_client::{HttpClient, HttpError, IntoUrl, RequestBuilder};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use super::{failed, part_span, watched};

/// Call another service in a span named after the method and `name`, such as
/// `GET prices`. `build` finishes the request: `|request| request.json(&order)`,
/// or `Ok` for one that needs nothing more.
///
/// The span holds the method, the host, the port and the status, never the
/// address with its path and query. It covers every try of a client that tries
/// again, and ends when the answer's headers are there.
///
/// The trace id stays home: see [`with_trace`].
///
/// ```no_run
/// use rustango::http::http_client::{HttpClient, HttpError};
/// use rustango_telemetry::send;
///
/// async fn prices(client: &HttpClient) -> Result<reqwest::Response, HttpError> {
///     send(client, reqwest::Method::GET, "http://prices.internal/7", "prices", Ok).await
/// }
/// ```
///
/// # Errors
/// As [`RequestBuilder::send`], and whatever `build` returns.
pub async fn send<B>(
    client: &HttpClient,
    method: Method,
    url: impl IntoUrl,
    name: &'static str,
    build: B,
) -> Result<Response, HttpError>
where
    B: FnOnce(RequestBuilder) -> Result<RequestBuilder, HttpError>,
{
    let url = url.into_url()?;
    let title = format!("{method} {name}");
    let span = part_span!("send", "client", title.as_str());
    span.set_attribute("http.request.method", method.as_str().to_owned());
    if let Some(host) = url.host_str() {
        span.set_attribute("server.address", host.to_owned());
    }
    if let Some(port) = url.port_or_known_default() {
        span.set_attribute("server.port", i64::from(port));
    }
    // `build` runs inside the span, so `with_trace` names it as the parent.
    let request = async { build(client.request(method, url))?.send().await };
    watched(span, request, |span, out| match out {
        Ok(answer) => {
            let status = answer.status();
            span.set_attribute("http.response.status_code", i64::from(status.as_u16()));
            if status.is_client_error() || status.is_server_error() {
                span.set_attribute("error.type", status.as_u16().to_string());
                span.set_status(opentelemetry::trace::Status::error(""));
            }
        }
        Err(e) => failed(span, kind(e)),
    })
    .await
}

/// Put the current trace into the headers of `request`, so the other service's
/// spans join it. Only for services you trust with the trace id, never for an
/// address a user typed in.
///
/// Give it to [`send`] as `build`, or call it inside your own.
///
/// # Errors
/// [`HttpError::Header`]; a trace never makes a header that is refused.
pub fn with_trace(request: RequestBuilder) -> Result<RequestBuilder, HttpError> {
    let mut headers = axum::http::HeaderMap::new();
    crate::inject(&mut headers);
    ["traceparent", "tracestate"]
        .into_iter()
        .filter_map(|name| Some((name, headers.get(name)?.to_str().ok()?)))
        .filter(|(_, value)| !value.is_empty())
        .try_fold(request, |request, (name, value)| {
            request.header(name, value)
        })
}

fn kind(e: &HttpError) -> &'static str {
    match e {
        HttpError::Reqwest(_) => "transport",
        HttpError::Header(_) => "header",
        HttpError::Url(_) => "url",
        HttpError::Target(_) => "refused_target",
        HttpError::Token(_) => "access_token",
        _ => "other",
    }
}
