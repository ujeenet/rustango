# SSO and social login

SSO lets people sign in with an account they have elsewhere: Google, Microsoft Entra ID, GitHub or any OpenID Connect provider. Cargo features: `sso` for your users, `admin-sso` for the admin, `oauth2` for the bare protocol; other names: OAuth2, OIDC, social login, single sign-on.

## When to use

- Use `sso` with `tenancy` for the users of a multi-tenant app, `admin-sso` for the admin of an app with one database.
- Use `oauth2` alone only when you build your own login on one database.
- For a program without a user, use the client credentials of the [HTTP client](http-client.md).

## Cargo feature

`oauth2` (in `batteries`), `sso`, `admin-sso` (not in `batteries`).

## Example

Providers are rows, not code. Turn on the feature, set `RUSTANGO_SECRET_KEY`, migrate, and add a row to "SSO providers" in the admin: `slug`, `label`, `kind`, `client_id`, `client_secret`, and `issuer_url` for `oidc`. At the provider, register the callback URL `<login page>/sso/<slug>/callback`.

The bare protocol, for your own login:

```rust
use rustango::auth::oauth2::providers;

fn main() {
    let callback = "https://shop.example.com/auth/callback";
    let google = providers::google("my-client-id", "my-client-secret", callback);
    // Send the browser to `url`. Keep `flow` in a sealed cookie (`seal_flow`).
    let (url, _flow) = google.begin();
    assert!(url.starts_with("https://accounts.google.com/"));
}
```

## Options

- Provider row: `allow_email_link` (off), `default_roles`, `role_map`, allowed email domains, sign-up on or off.
- One provider for many tenants: a shared provider in the operator console.

## Errors

- The page shows one general message. The reason is in the server log (`sso refused`) and in the audit log.
- `manage check --deploy` finds a provider that would refuse everybody.

## Traps

- The same email is not enough: a person is linked by the provider's own id. An existing user needs `allow_email_link` or a link made by an admin.
- The callback URL must be the same to the last character, for every host.
- Without `RUSTANGO_SECRET_KEY` the client secret cannot be saved.
- A provider on your own network is blocked until you list it: in `RUSTANGO_OUTBOUND_ALLOW`, or in `RUSTANGO_TENANT_OUTBOUND_ALLOW` for a provider that a tenant admin added.

## Full guide

[SSO](https://github.com/ujeenet/rustango/blob/main/docs/sso.md)
