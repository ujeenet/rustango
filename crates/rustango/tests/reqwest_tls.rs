//! reqwest runs on rustls with ring and the pinned webpki roots, against
//! local fake servers: plain HTTP, TLS with a root added explicitly, and
//! the outbound check.
#![cfg(feature = "http-client")]

use std::net::SocketAddr;
use std::sync::Arc;

use rustango::http::http_client::HttpClient;
use rustango::http::outbound::{Egress, TargetError};
use rustango::http::reqwest::{client, client_builder, FromReqwest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const CERT: &[u8] = include_bytes!("fixtures/tls/leaf.pem");
const ROOT: &[u8] = include_bytes!("fixtures/tls/ca.pem");
const KEY: &[u8] = include_bytes!("fixtures/tls/leaf.key.pem");

/// Answers every request with `ok` over TLS on 127.0.0.1.
#[allow(deprecated)] // ring, as the framework uses; deprecated in rustls 0.23.48
async fn tls_server() -> SocketAddr {
    let certs = rustls_pemfile_certs(CERT);
    let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::try_from(pem_body(KEY)).unwrap();
    let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let mut buf = [0u8; 2048];
                let _ = tls.read(&mut buf).await;
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    addr
}

fn pem_body(pem: &[u8]) -> Vec<u8> {
    use base64::Engine;
    let text = std::str::from_utf8(pem).unwrap();
    let b64: String = text.lines().filter(|l| !l.starts_with("-----")).collect();
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap()
}

fn rustls_pemfile_certs(
    pem: &[u8],
) -> Vec<tokio_rustls::rustls::pki_types::CertificateDer<'static>> {
    vec![pem_body(pem).into()]
}

async fn plain_server() -> SocketAddr {
    let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test]
async fn plain_http_works() {
    let addr = plain_server().await;
    let body = client()
        .get(format!("http://{addr}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "ok");
    let wrapped = HttpClient::from_reqwest(client());
    let resp = wrapped.get(format!("http://{addr}/")).send().await.unwrap();
    assert!(resp.status().is_success());
}

#[tokio::test]
async fn a_self_signed_root_is_trusted_only_when_added() {
    let addr = tls_server().await;
    let url = format!("https://localhost:{}/", addr.port());

    // The pinned webpki roots do not know this root: verification is on.
    let err = client().get(&url).send().await.unwrap_err();
    assert!(err.is_connect(), "{err:?}");

    // Added explicitly, it joins the pinned roots.
    let cert = reqwest_cert(ROOT);
    let ok = client_builder()
        .tls_certs_merge([cert])
        .build()
        .unwrap()
        .get(&url)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.text().await.unwrap(), "ok");
}

fn reqwest_cert(pem: &[u8]) -> reqwest::Certificate {
    reqwest::Certificate::from_pem(pem).unwrap()
}

#[tokio::test]
async fn the_pinned_roots_are_loaded() {
    // `tls_certs_only` replaces the platform verifier, so the bundle must be in.
    assert!(rustango::http::reqwest::pinned_root_count() > 100);
}

#[tokio::test]
async fn outbound_still_refuses_private_targets() {
    let addr = plain_server().await;
    let err = Egress::public()
        .unwrap()
        .check(&format!("http://{addr}/"))
        .await
        .err()
        .expect("loopback is refused");
    assert!(matches!(err, TargetError::Blocked), "{err}");
}
