//! The facts the sign-in page's side panel lists. Each row is read from
//! this server's configuration when the page renders; a fact the caller
//! cannot know is left out, never guessed.

/// What one login surface knows about itself.
pub(crate) struct LoginFacts {
    /// `Some(true)` when an enrolled account must enter a TOTP code;
    /// `None` when this surface has no second factor to report.
    pub(crate) two_factor: Option<bool>,
    /// Enabled single sign-on providers.
    pub(crate) sso_providers: usize,
    /// The session cookie carries `Secure`.
    pub(crate) secure_cookie: bool,
}

#[derive(serde::Serialize)]
struct Row {
    label: &'static str,
    value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    on: Option<bool>,
}

impl LoginFacts {
    /// The rows for the template's `login_facts`.
    pub(crate) fn rows(&self) -> serde_json::Value {
        let mut rows = Vec::with_capacity(4);
        let methods = match self.sso_providers {
            0 => "Password".to_owned(),
            1 => "Password · SSO".to_owned(),
            n => format!("Password · SSO ({n})"),
        };
        rows.push(Row {
            label: "Sign-in",
            value: methods,
            on: None,
        });
        if let Some(on) = self.two_factor {
            rows.push(Row {
                label: "Two-factor",
                value: if on { "TOTP when enrolled" } else { "Off" }.to_owned(),
                on: Some(on),
            });
        }
        // The admin session cookies are always HttpOnly and SameSite=Lax.
        let cookie = if self.secure_cookie {
            "HttpOnly · SameSite=Lax · Secure"
        } else {
            "HttpOnly · SameSite=Lax"
        };
        rows.push(Row {
            label: "Session cookie",
            value: cookie.to_owned(),
            on: Some(self.secure_cookie),
        });
        // Every admin create, update, delete and action writes an audit row.
        rows.push(Row {
            label: "Audit log",
            value: "On".to_owned(),
            on: Some(true),
        });
        serde_json::to_value(rows).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::LoginFacts;

    #[test]
    fn leaves_out_what_it_does_not_know() {
        let rows = LoginFacts {
            two_factor: None,
            sso_providers: 0,
            secure_cookie: false,
        }
        .rows();
        let text = rows.to_string();
        assert!(!text.contains("Two-factor"), "{text}");
        assert!(!text.contains("Secure"), "{text}");
        assert!(!text.contains("TLS"), "{text}");
        let rows = LoginFacts {
            two_factor: Some(true),
            sso_providers: 2,
            secure_cookie: true,
        }
        .rows()
        .to_string();
        assert!(rows.contains("SSO (2)") && rows.contains("Secure") && rows.contains("TOTP"));
    }
}
