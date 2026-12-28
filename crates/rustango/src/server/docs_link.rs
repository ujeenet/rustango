//! The "Docs" link of the admin and the operator console.

/// The docs of the rustango version this app is built with.
pub(crate) const VERSION_DOCS_URL: &str = concat!(
    "https://rustango.com/",
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR"),
    "/"
);

/// Where the "Docs" link of the admin and the operator console goes. The
/// default is the rustango docs of the version the app is built with. Only
/// signed-in users see the link, and the server never opens it.
///
/// In settings it is `[admin] docs_link`: `false` hides the link, a text is
/// its URL, and `true` is the default.
///
/// ```
/// use rustango::server::DocsLink;
///
/// assert!(DocsLink::to("https://wiki.example.com/admin").is_ok());
/// assert!(DocsLink::to("/handbook").is_ok());
/// assert!(DocsLink::to("javascript:alert(1)").is_err());
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "Setting")]
pub struct DocsLink(Target);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Target {
    #[default]
    VersionDocs,
    Hidden,
    /// Checked by [`DocsLink::to`].
    Url(String),
}

/// A URL [`DocsLink::to`] refuses.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("docs_link `{0}` must be an http:// or https:// address, or a path on this site such as /handbook")]
pub struct DocsLinkError(String);

impl DocsLink {
    /// No link.
    #[must_use]
    pub fn hidden() -> Self {
        Self(Target::Hidden)
    }

    /// Link to `url`: an `http://` or `https://` address, or a path on this site.
    ///
    /// # Errors
    /// [`DocsLinkError`] for anything else, such as `javascript:` or `//host`.
    pub fn to(url: impl Into<String>) -> Result<Self, DocsLinkError> {
        let url = url.into();
        if is_web_address(&url) || is_site_path(&url) {
            Ok(Self(Target::Url(url)))
        } else {
            Err(DocsLinkError(url))
        }
    }

    /// The link's address; `None` when hidden.
    #[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
    pub(crate) fn url(&self) -> Option<&str> {
        match &self.0 {
            Target::VersionDocs => Some(VERSION_DOCS_URL),
            Target::Hidden => None,
            Target::Url(url) => Some(url),
        }
    }
}

/// Browsers drop control characters and read `\` as `/`, so neither may hide a host.
fn is_plain(url: &str) -> bool {
    !url.chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
}

fn is_web_address(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        && !rest.is_empty()
        && !rest.starts_with(['/', '?', '#', ':', '@'])
        && is_plain(url)
}

fn is_site_path(url: &str) -> bool {
    url.starts_with('/')
        && is_plain(url)
        && crate::http::urls::url_has_allowed_host_and_scheme(url, &[], false)
}

/// `[admin] docs_link` as written.
#[derive(serde::Deserialize)]
#[serde(untagged, expecting = "expected true, false or a URL")]
enum Setting {
    Shown(bool),
    Url(String),
}

impl TryFrom<Setting> for DocsLink {
    type Error = DocsLinkError;

    fn try_from(setting: Setting) -> Result<Self, DocsLinkError> {
        match setting {
            Setting::Shown(true) => Ok(Self::default()),
            Setting::Shown(false) => Ok(Self::hidden()),
            // Empty counts as unset, as for the other `[admin]` texts.
            Setting::Url(url) if url.is_empty() => Ok(Self::default()),
            Setting::Url(url) => Self::to(url),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_the_docs_of_this_version() {
        let mut parts = env!("CARGO_PKG_VERSION").split('.');
        let (major, minor) = (parts.next().unwrap(), parts.next().unwrap());
        let url = format!("https://rustango.com/{major}.{minor}/");
        assert_eq!(DocsLink::default().url(), Some(url.as_str()));
        assert_eq!(DocsLink::hidden().url(), None);
    }

    #[test]
    fn only_web_addresses_and_site_paths_are_links() {
        for ok in [
            "https://wiki.example.com",
            "HTTP://wiki.example.com:8080/a?b=c#d",
            "/",
            "/handbook/admin?x=1",
            "/%2F%2Fevil.example",
        ] {
            assert_eq!(DocsLink::to(ok).unwrap().url(), Some(ok));
        }
        for bad in [
            "",
            " ",
            "handbook",
            "javascript:alert(1)",
            "JaVaScRiPt://x/%0aalert(1)",
            "data:text/html,x",
            "ftp://example.com/x",
            "//evil.example/x",
            "/\\evil.example/x",
            "/\t/evil.example/x",
            " https://example.com",
            "https://",
            "https:///x",
            "https://?x",
            "https:example.com",
            "https://exa mple.com",
            "https://example.com\\@evil.example",
            "https://example.com/\nx",
        ] {
            assert!(DocsLink::to(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_setting_is_a_switch_or_a_url() {
        let read = |v: serde_json::Value| serde_json::from_value::<DocsLink>(v);
        assert_eq!(read(true.into()).unwrap(), DocsLink::default());
        assert_eq!(read("".into()).unwrap(), DocsLink::default());
        assert_eq!(read(false.into()).unwrap(), DocsLink::hidden());
        assert_eq!(read("/help".into()).unwrap().url(), Some("/help"));
        let err = read("javascript:1".into()).unwrap_err().to_string();
        assert!(
            err.contains("docs_link") && err.contains("https://"),
            "{err}"
        );
        let err = read(3.into()).unwrap_err().to_string();
        assert!(err.contains("true, false or a URL"), "{err}");
    }
}
