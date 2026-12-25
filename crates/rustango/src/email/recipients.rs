//! Which addresses mail may go to: a staging copy of live data must not
//! write to the real people in it.

use std::sync::Arc;

use async_trait::async_trait;

use super::{mailbox_parts, BoxedMailer, Email, MailError, Mailer};

/// The only recipients mail may go to: `[mail] allow_recipients`.
///
/// [`from_settings`](super::from_settings) and
/// [`Cli::mailer`](crate::manage::Cli::mailer) apply the setting;
/// [`wrap`](Self::wrap) does it for a mailer you build and use yourself.
#[derive(Debug, Clone)]
pub struct RecipientAllowList {
    allowed: Vec<Allowed>,
}

#[derive(Debug, Clone, PartialEq)]
enum Allowed {
    /// `*@domain`.
    Domain(String),
    Address {
        user: String,
        domain: String,
    },
}

impl RecipientAllowList {
    /// `entries` are exact addresses (`ada@example.com`) and whole domains
    /// (`*@example.com`, its subdomains not included). None refuses all mail.
    ///
    /// # Errors
    /// [`MailError::Config`] for an entry that is neither, so a typo does not
    /// read as "never matches".
    pub fn parse<I>(entries: I) -> Result<Self, MailError>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let allowed = entries
            .into_iter()
            .map(|e| Allowed::parse(e.as_ref()))
            .collect::<Result<_, _>>()?;
        Ok(Self { allowed })
    }

    /// A mailer that refuses what [`check`](Self::check) refuses and gives
    /// the rest to `mailer`.
    #[must_use]
    pub fn wrap(self, mailer: BoxedMailer) -> BoxedMailer {
        Arc::new(AllowListMailer { list: self, mailer })
    }

    /// Check To, Cc and Bcc of `email`. One recipient outside the list
    /// refuses the whole message.
    ///
    /// # Errors
    /// [`MailError::RecipientNotAllowed`], naming each one;
    /// [`MailError::InvalidMessage`] for an address that cannot be read;
    /// [`MailError::BadHeader`] for a custom `To`, `Cc` or `Bcc` header.
    pub fn check(&self, email: &Email) -> Result<(), MailError> {
        // A mailer that passes custom headers on would mail these too.
        let hidden = email.headers.iter().find(|(name, _)| {
            ["to", "cc", "bcc"]
                .iter()
                .any(|h| name.trim().eq_ignore_ascii_case(h))
        });
        if let Some((name, _)) = hidden {
            return Err(MailError::BadHeader(format!(
                "`{name}` is set from the Email fields, not a custom header"
            )));
        }
        let mut refused = Vec::new();
        for addr in email.to.iter().chain(&email.cc).chain(&email.bcc) {
            let (user, domain) = mailbox_parts(addr)?;
            let domain = domain_key(&domain);
            let ok = self.allowed.iter().any(|a| match a {
                Allowed::Domain(d) => *d == domain,
                Allowed::Address { user: u, domain: d } => *u == user && *d == domain,
            });
            if !ok {
                refused.push(format!("{user}@{domain}"));
            }
        }
        if refused.is_empty() {
            return Ok(());
        }
        Err(MailError::RecipientNotAllowed(refused))
    }
}

impl Allowed {
    fn parse(entry: &str) -> Result<Self, MailError> {
        let bad = || {
            MailError::Config(format!(
                "allow_recipients: `{entry}` is neither an address nor `*@domain`"
            ))
        };
        // `*` is a legal local part, so `*@domain` parses as an address.
        let (user, domain) = mailbox_parts(entry).map_err(|_| bad())?;
        // A display name, or a `*` that looks like a pattern but is not one.
        if format!("{user}@{domain}") != entry || (user != "*" && user.contains('*')) {
            return Err(bad());
        }
        let domain = domain_key(&domain);
        Ok(if user == "*" {
            Self::Domain(domain)
        } else {
            Self::Address { user, domain }
        })
    }
}

/// `domain` in lower case and ASCII, so `Bücher.de` is `xn--bcher-kva.de`.
fn domain_key(domain: &str) -> String {
    idna::domain_to_ascii(domain).unwrap_or_else(|_| domain.to_lowercase())
}

struct AllowListMailer {
    list: RecipientAllowList,
    mailer: BoxedMailer,
}

#[async_trait]
impl Mailer for AllowListMailer {
    async fn send(&self, email: &Email) -> Result<(), MailError> {
        self.list.check(email)?;
        self.mailer.send(email).await
    }

    fn is_process_local(&self) -> bool {
        self.mailer.is_process_local()
    }

    fn is_observed(&self) -> bool {
        self.mailer.is_observed()
    }
}

#[cfg(test)]
mod tests {
    use super::super::InMemoryMailer;
    use super::*;

    fn list(entries: &[&str]) -> RecipientAllowList {
        RecipientAllowList::parse(entries).expect("a good list")
    }

    fn mail(to: &str) -> Email {
        Email::new().to(to).subject("s").body("b")
    }

    #[test]
    fn an_address_or_its_domain_must_be_listed() {
        let l = list(&["ada@example.com", "*@Team.Example.org", "*@bücher.de"]);
        for ok in [
            "ada@example.com",
            "ada@EXAMPLE.com",
            "Ada Lovelace <ada@example.com>",
            "anyone@team.example.org",
            "x@xn--bcher-kva.de",
            "x@BÜCHER.de",
        ] {
            l.check(&mail(ok)).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for no in [
            "eve@example.com",
            "Ada@example.com",
            "x@sub.team.example.org",
            "x@example.org",
            "x@eteam.example.org",
            // The address counts, not the display name.
            "\"ada@example.com\" <eve@evil.test>",
        ] {
            let e = l.check(&mail(no)).expect_err(no);
            assert!(matches!(e, MailError::RecipientNotAllowed(_)), "{no}: {e}");
            assert!(!e.is_retryable());
        }
    }

    #[test]
    fn to_cc_and_bcc_are_checked_and_every_refusal_named() {
        let l = list(&["*@example.com"]);
        let e = l
            .check(
                &mail("a@example.com")
                    .to("to@x.test")
                    .cc("cc@x.test")
                    .bcc("Bcc <bcc@x.test>"),
            )
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "recipient not allowed: to@x.test, cc@x.test, bcc@x.test \
             (not in [mail] allow_recipients); nothing was sent"
        );
        for one in [
            mail("a@example.com").cc("x@x.test"),
            mail("a@example.com").bcc("x@x.test"),
        ] {
            assert!(l.check(&one).is_err());
        }
        // Two in one string, or a custom header, is no way around.
        assert!(l.check(&mail("a@example.com, x@x.test")).is_err());
        let hidden = mail("a@example.com").header("BCC", "x@x.test");
        assert!(matches!(l.check(&hidden), Err(MailError::BadHeader(_))));
    }

    #[test]
    fn a_wrong_entry_is_refused() {
        for bad in [
            "",
            "*",
            "example.com",
            "@example.com",
            "*@",
            "*@*",
            "*@*.example.com",
            "a*@example.com",
            "Ada <ada@example.com>",
            " ada@example.com",
            "a@example.com,b@example.com",
        ] {
            let e = RecipientAllowList::parse([bad]).expect_err(bad);
            assert!(matches!(e, MailError::Config(_)), "{bad}: {e}");
        }
    }

    #[tokio::test]
    async fn the_wrapped_mailer_gets_only_allowed_mail() {
        let inner = Arc::new(InMemoryMailer::new());
        let m = list(&["*@example.com"]).wrap(inner.clone());
        assert!(m.is_process_local(), "as the mailer inside");
        m.send(&mail("a@example.com")).await.unwrap();
        m.send(&mail("a@example.com").bcc("x@x.test"))
            .await
            .unwrap_err();
        assert_eq!(inner.count(), 1);

        // An empty list refuses all.
        let none = list(&[]).wrap(inner.clone());
        none.send(&mail("a@example.com")).await.unwrap_err();
        assert_eq!(inner.count(), 1);
    }
}
