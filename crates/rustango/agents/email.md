# Email and notifications

This builds and sends email, and can send one message over several channels at once: mail, a database row, a chat. Cargo features: `email`, `email-smtp` for real delivery, `notifications` for several channels; other names: mailer, SMTP, transactional mail, alerts, Slack message.

## When to use

- Use it for every mail your app sends.
- Send from a [job](jobs.md), not from the request: a slow mail server should not make people wait.

## Cargo feature

`email` (default), `email-smtp`, `notifications` (both in `batteries`).

## Example

```rust
use rustango::email::{Email, InMemoryMailer, Mailer};
use rustango::notifications::{
    notify, Notifiable, Notification, NotificationContext, NotificationDispatch,
};

struct User { id: i64, email: String }

impl Notifiable for User {
    fn notification_id(&self) -> Option<i64> {
        Some(self.id)
    }
}

struct Welcome;

impl Notification<User> for Welcome {
    fn build(&self, user: &User) -> NotificationDispatch {
        NotificationDispatch {
            email: Some(Email::new().to(&user.email).subject("Welcome").body("Hello!")),
            database: None, // Some(json) stores a row
            log: Some(format!("welcomed {}", user.id)),
            broadcast: None, // e.g. a Slack webhook
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // In an app: rustango::email::from_settings(&settings.mail)?
    let mailer = std::sync::Arc::new(InMemoryMailer::new());
    let mail = Email::new().to("ada@example.com").from("shop@example.com");
    mailer.send(&mail.subject("Your order").body("It is on its way.")).await?;

    let ada = User { id: 1, email: "ada@example.com".into() };
    let ctx = NotificationContext::new().with_mailer(mailer.clone());
    assert!(notify(&ada, &Welcome, &ctx).await.no_failures());
    Ok(())
}
```

## Options

- `[mail] backend`: `console` (default while you develop), `smtp`, `file`, `memory`, `null`; `smtp_host`, `from_address`, `allow_recipients`.
- The password: `RUSTANGO__MAIL__SMTP_PASSWORD`, never in the file.
- `Cli::mailer(m)` sets one mailer for the app; handlers take `Extension<BoxedMailer>`.
- `cargo run -- sendtestemail --to you@example.com`.

## Errors

- `MailError`: a bad address, or the server is away. `e.is_retryable()` tells you whether to try again.

## Traps

- In production `backend` must be set, or the app does not start mail.
- `allow_recipients` keeps a test server from mailing real customers.
- The database channel writes to a table that you create in your own migration.

## Full guide

[Email](https://github.com/ujeenet/rustango/blob/main/docs/email.md)
