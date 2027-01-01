//! The `Authorization: Basic` credential.

use base64::Engine as _;

/// `(username, password)` of an `Authorization` value. The scheme is
/// case-insensitive (RFC 9110 §11.1); `None` when it is not a Basic credential.
pub(crate) fn credentials(value: &str) -> Option<(String, String)> {
    let (scheme, encoded) = value.trim_start().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, password) = text.split_once(':')?;
    Some((user.to_owned(), password.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::credentials;

    #[test]
    fn the_scheme_is_case_insensitive_and_the_password_keeps_its_colons() {
        // base64 of "alice:a:b".
        for value in [
            "Basic YWxpY2U6YTpi",
            "basic YWxpY2U6YTpi",
            "BASIC  YWxpY2U6YTpi ",
        ] {
            assert_eq!(
                credentials(value),
                Some(("alice".to_owned(), "a:b".to_owned())),
                "{value}"
            );
        }
        for value in [
            "Bearer YWxpY2U6YTpi",
            "Basic",
            "Basic !!",
            "Basic bm9jb2xvbg==",
        ] {
            assert_eq!(credentials(value), None, "{value}");
        }
    }
}
