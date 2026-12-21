# Account flows and signed links

This makes the links that apps send by email: reset a password, confirm an address, sign in with a link. Cargo features: `auth_flows`, and `signed_url` for signing any link yourself; other names: forgot password, email verification, magic link, temporary download link.

## When to use

- Use `auth_flows` for links that change an account or sign somebody in.
- Use `signed_url` for a link that only opens something, such as a download that ends in an hour.
- Don't store reset tokens in a table of your own: the signature and the end time are in the link.

## Cargo feature

`auth_flows`, `signed_url` (both in `batteries`).

## Example

```rust
use std::time::Duration;

use rustango::crypto::signed_url::{sign, verify, SignedUrlError};

fn main() {
    let secret = b"at-least-32-bytes-from-your-environment!";
    let link = sign(
        "https://shop.example.com/files/42?user=7",
        secret,
        Some(Duration::from_secs(3600)), // None = it never ends
    );
    assert!(verify(&link, secret).is_ok());

    let changed = link.replace("user=7", "user=8");
    assert!(matches!(verify(&changed, secret), Err(SignedUrlError::InvalidSignature)));
}
```

For accounts use `rustango::auth::flows`: `PasswordReset`, `EmailVerification` and `MagicLink`. Each has `issue(..)`, which makes the link, and `verify_single_use(..)`. The guide has a complete example with routes and emails.

## Options

- The end time of the link.
- Single use: `verify_single_use` with a cache that remembers used links; share that cache (Redis) between servers.

## Errors

- `SignedUrlError::Expired`: offer a new link. `InvalidSignature`: somebody changed the link, answer 401.

## Traps

- `verify` alone accepts the same link many times. For a login or a reset use the single-use form.
- Verify the full public URL, with `https://` and the host. The URL a handler sees has only the path.
- Always answer "if the address exists, we sent a mail". Any other answer tells who has an account.
- Send the mail from a [job](jobs.md), and seal that job: the link is a secret.

## Full guide

[Account flows](https://github.com/ujeenet/rustango/blob/main/docs/auth-flows.md)
