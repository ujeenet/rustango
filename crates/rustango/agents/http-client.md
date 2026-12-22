# HTTP client and webhooks

This calls other services safely (retries, no private addresses, app logins), checks webhooks you get, and delivers webhooks you send. Cargo features: `http-client`, `webhook` to check, `webhook-delivery` to send; other names: outgoing requests, SSRF guard, OAuth2 client credentials, callbacks.

## When to use

- Use `HttpClient` to call an API.
- Use `Egress` for every URL that a user or a tenant typed: it refuses your private network.
- `webhook` for "Stripe calls us", `webhook-delivery` for "we call our customers".

## Cargo feature

`http-client`, `webhook`, `webhook-delivery` (all in `batteries`).

## Example

```rust
use rustango::http::http_client::{ClientCredentials, HttpClient, HttpError};
use rustango::http::outbound::Egress;
use rustango::http::webhook::{sign, verify_signature, SignatureFormat};

/// A link from a user: public addresses only, checked again at every redirect.
async fn preview(url: &str) -> Result<String, Box<dyn std::error::Error>> {
    let client = HttpClient::builder().egress(Egress::public()?).redirects(3).build()?;
    Ok(client.get(url).send().await?.text().await?)
}

/// An API that wants a token for your app. The client gets and renews it.
fn orders_api(secret: String) -> Result<HttpClient, HttpError> {
    let login = ClientCredentials::new("https://login.example.com/token", "my-app", secret)
        .scope("orders.read");
    HttpClient::builder().client_credentials(login).build()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A webhook you got: check the raw body before you read it.
    let format = SignatureFormat::HexSha256WithPrefix; // GitHub's form
    let header = sign(format, b"shared secret", b"{\"id\":1}")?;
    assert!(verify_signature(format, b"shared secret", b"{\"id\":1}", &header));
    assert!(!verify_signature(format, b"shared secret", b"{\"id\":2}", &header));
    let _ = (preview, orders_api);
    Ok(())
}
```

## Options

- `RetryPolicy::default().retry_if(|status, headers| ..)`; GET is repeated on 408, 429 and 5xx, a POST only with `.send_with_retry(true)`.
- `RUSTANGO_OUTBOUND_ALLOW` (your own hosts), `RUSTANGO_TENANT_OUTBOUND_ALLOW` (for `Egress::tenant_allowed()`), `RUSTANGO_OUTBOUND_PROXY`.
- Sending: `WebhookSubscription` with `max_attempts`, `retry_backoff`; it runs on a [job](jobs.md) queue.

## Errors

- `HttpError::Target`: a refused address. `HttpError::Token`: the login failed.

## Traps

- A plain `HttpClient` has no address check: add `.egress(..)`.
- Stripe and Slack sign the time and the body together, and you must check the time, see the guide.
- Read a webhook as `Bytes`. A body that was parsed and written again has another signature.
- Use one client per API: the token goes to every URL you call with it.

## Full guide

[User-supplied URLs](https://github.com/ujeenet/rustango/blob/main/docs/security.md#fetching-user-supplied-urls) · [Webhooks](https://github.com/ujeenet/rustango/blob/main/docs/security.md#verifying-incoming-webhooks)
