# HMAC request signing

HMAC signing proves **both who sent a request and that it wasn't altered in
flight**. The client signs each request with a shared secret; the server
recomputes the signature and compares. Unlike a bearer [API key](auth-api-keys.md)
— which is replayable if captured — an HMAC signature covers the method, host,
path, query, timestamp, and body, so a tampered or stale request is rejected. It's the
scheme AWS SigV4 and webhook signatures use, and **Rustango** ships it as one
tower layer.

[![HMAC signing in Rustango: the client signs method+path+query+date+body-hash with a shared secret; HmacAuthLayer recomputes and constant-time compares, rejecting tampered or stale requests](img/auth-hmac.png)](img/auth-hmac.png)

> **New to a term here?** *HMAC*, *shared secret*, *replay*, *constant-time compare* —
> see the [glossary](glossary.md).

> **Source:** `rustango::auth::hmac_auth` (`HmacAuthLayer`, `KeyResolver`,
> `KeyTenantResolver`, `RequestToSign`, `sign_now`, `sign_request`) — behind the `hmac-auth` feature (in `batteries`, not in the default set; replay
> protection additionally needs `cache`, and `bind_tenants` / `KeyTenantResolver`
> need `tenancy`).
>
> **Runnable version:** every snippet is copied from
> [`auth_hmac_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_hmac_doc.rs)
> (`cargo test -p rustango --test auth_hmac_doc`).

## Table of contents

- [When to use it](#when-to-use-it)
- [What gets signed](#what-gets-signed)
- [Server: verify with the layer](#server-verify-with-the-layer)
- [Client: sign a request](#client-sign-a-request)
- [Multi-tenant apps](#multi-tenant-apps)
- [Clock skew and replay](#clock-skew-and-replay)
- [Limits](#limits)
- [See also](#see-also)

---

## When to use it

| Use… | When |
|---|---|
| [API key](auth-api-keys.md) (Bearer) | Simple machine auth; capture risk is acceptable (TLS, short rotation). |
| **HMAC signing** | You need **per-request integrity + replay resistance** — webhooks, partner APIs, anything where a captured request must not be reusable or modifiable. |
| [JWT](auth-jwt.md) | Stateless, self-describing user tokens with claims. |

HMAC needs both sides to hold the same secret out-of-band (you provision it),
and reasonably synced clocks.

---

## What gets signed

The client builds a canonical string and HMAC-SHA256s it with the shared secret:

```text
<UPPERCASE-METHOD>\n
<LOWERCASE-HOST>\n
<PATH>\n
<SORTED-QUERY>\n
<X-DATE>\n
<HEX-SHA256(BODY)>
```

Two request headers carry the result:

- `X-Date` — an RFC 3339 timestamp (also part of the signed string). Fractions of
  a second are allowed: `2026-12-22T10:15:30.123456789Z`.
- `Authorization: HMAC-SHA256 keyId=<id>,signature=<base64>`

Because the query is **sorted** on both ends, `?b=2&a=1` and `?a=1&b=2` produce
the same signature. Because the body is hashed into the string, changing a single
byte invalidates it.

The host is the `Host` header (or the HTTP/2 authority) without its port,
lowercased. A request whose `Host` and authority name different hosts is a
`401`. Unpinned, the layer trusts the
request's own `Host`, so a request replayed to another service that shares the
key, with `Host` still naming the first, passes. When services share a key, pin
each one with `.host("api.example.com")` or put it behind a proxy that enforces
`Host`. Pin it too behind a proxy that rewrites `Host`.

---

## Server: verify with the layer

`HmacAuthLayer::new` takes a **`KeyResolver`** — a closure mapping a `keyId` to
its secret (`None` ⇒ unknown key ⇒ 401). Attach it as a normal tower layer in
front of the routes you want to protect:

```rust
use std::sync::Arc;
use rustango::auth::hmac_auth::{HmacAuthLayer, KeyResolver};
use tower::Layer;

// Resolve key ids to secrets — back this with your DB / secret store.
let resolver: KeyResolver = Arc::new(|key_id: &str| {
    (key_id == "k_demo").then(|| b"shared-secret-at-least-32-bytes-long!!".to_vec())
});

let layer = HmacAuthLayer::new(resolver)
    .tolerance_secs(300);                 // ±5 min clock-skew window (default)

let app = protected_router.layer(layer);
```

A correctly-signed request passes; tamper with the body, drop `X-Date`, or sign
with an unknown key and it's a `401`:

```rust
// correctly signed            → 200
// body changed after signing  → 401  (signature mismatch)
// missing X-Date header       → 401
// keyId the resolver rejects  → 401
```

> **Which key signed.** After a good signature the layer leaves an
> `auth::ApiKeyId` (`hmac:<keyId>`, never the secret) in the request extensions;
> read it for audit lines or a per-key rate limit (see
> [API keys](auth-api-keys.md#authenticating-requests)). There is no user
> extractor: HMAC proves the message, not a user session. Rejections are JSON error responses, not a typed error you match on: `401`
> for a bad or missing signature, date or key, `413` for a body over the limit,
> and, with `bind_tenants`, `403` for the wrong tenant (`503` when the tenant
> lookup fails).

---

## Client: sign a request

`sign_now` signs with the current time and returns the two header values to
attach (`sign_request` is the variant that takes an explicit RFC 3339 date):

```rust
use rustango::auth::hmac_auth::sign_now;

let body = br#"{"amount": 100}"#;
let (x_date, authorization) =
    sign_now("k_demo", b"shared-secret-at-least-32-bytes-long!!",
             "POST", "api.example.com", "/api/charge", "", body);

// Attach both headers and send the EXACT body you signed:
let req = http::Request::post("/api/charge")
    .header("x-date", x_date)
    .header("authorization", authorization)
    .body(body.to_vec())?;
```

The signature is base64; the body-hash inside the canonical string is hex. Send
the body byte-for-byte as signed — any proxy that rewrites it (recompression,
JSON re-serialization) breaks verification.

---

## Multi-tenant apps

The tenant header and the port are not signed by default, and the layer knows
no tenant. On a tenant-resolved app:

- `.bind_tenants(tenant_of)` maps each key id to the tenant (`TenantSlug`: slug and org id) it may act
  for (a `KeyTenantResolver`; `None` means the key may act for any tenant).
  The layer resolves the request's tenant with the mounted tenant context and
  answers `403` when it differs, or when there is none. It runs after the
  signature check.
- `.signed_headers(["x-org"])` adds headers to the signed string, and
  `.sign_port()` adds the port in `Host`. Each adds a `name:value` line, sorted
  by name. The client signs the same list with `RequestToSign::header` and
  `port`; a header the request leaves out signs as empty.

---

## Clock skew and replay

The `X-Date` timestamp bounds replay: a request whose date is outside
`tolerance_secs` (default ±300 s) is rejected, so a captured request is only
reusable inside that short window. To close it entirely, attach a **nonce store**
(any `cache::Cache`) and each signature can be spent only once. A verified
signature is kept for twice `tolerance_secs`, and a repeat gets a `401`:

```rust
use rustango::cache::InMemoryCache;

let layer = HmacAuthLayer::new(resolver)
    .tolerance_secs(120)
    .nonce_store(Arc::new(InMemoryCache::new()));  // reject replays
```

Without `.nonce_store`, the layer uses the app's shared cache
(`cache::configure_shared`, or `[cache] backend = "redis"` with the `Cli`) when
there is one. In production use a **shared** store (Redis) so the protection
holds across replicas — an in-process cache only guards one instance, and boot
warns about it. A `NullCache` stores nothing, so boot warns that it never counts.
The replay check fails open on a cache error (availability over the narrow
in-window risk) and logs a warning for that request;
`.on_store_error(OnStoreError::Deny)` answers `503` instead.

**Give every request its own date.** The replay check knows a request by its
signature. Two equal requests with the same date have the same signature, so the
second one gets `401 replayed request`. `sign_now` never uses a date twice in one
process. If you call `sign_request`, or write a client in another language, use
milliseconds or better, and sign again with a new date when you retry.

---

## Limits

- **Symmetric ±skew, RFC 3339 dates.** Both clocks must be roughly synced; the
  client must send the same timestamp it signed (`sign_now` returns it for you).
- **Full body buffering.** The body is read into memory to hash it (default cap
  10 MiB → `413`; raise with `.body_limit(n)` but mind memory). Streaming bodies
  aren't supported.
- **Signature is base64 on the wire, body-hash is hex** — easy to mix up when
  writing a client in another language.
- **Keep the layer outermost** relative to anything that mutates the body.

---

## See also

- [API keys](auth-api-keys.md) — simpler bearer credential when integrity/replay
  aren't a concern.
- [Auth backends](auth-backends.md) — for identifying a *user* per request (HMAC
  proves message integrity, not a session identity).
- [Webhooks](security.md) — the inbound counterpart: verifying signatures on
  events you receive.
- [Middleware](middleware.md) — how tower layers attach and order.
