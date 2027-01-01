//! Parsed policy values: email domains, emails and plain token lists.

use crate::sql::UnsavedRow;
use std::fmt;
use std::str::FromStr;

/// Why a stored policy value does not parse. A provider with one refuses
/// every sign-in until it is fixed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PolicyError(pub String);

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PolicyError {}

fn bad(what: impl Into<String>) -> PolicyError {
    PolicyError(what.into())
}

/// One domain rule: `client.org` matches only that domain, `*.client.org`
/// only its subdomains. Matching is on whole labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainRule {
    domain: String,
    subdomains: bool,
}

impl DomainRule {
    /// The domain, without the `*.`.
    #[must_use]
    pub fn domain(&self) -> &str {
        &self.domain
    }

    /// Whether `host` (any ASCII case, trailing dot allowed) is covered.
    #[must_use]
    pub fn matches(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if !self.subdomains {
            return host == self.domain;
        }
        host.len() > self.domain.len() + 1
            && host.ends_with(&self.domain)
            && host.as_bytes()[host.len() - self.domain.len() - 1] == b'.'
    }
}

fn valid_label(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 63
        && !l.starts_with('-')
        && !l.ends_with('-')
        && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl FromStr for DomainRule {
    type Err = PolicyError;

    fn from_str(s: &str) -> Result<Self, PolicyError> {
        let raw = s.trim();
        let (subdomains, rest) = match raw.strip_prefix("*.") {
            Some(rest) => (true, rest),
            None => (false, raw),
        };
        let domain = rest.trim_end_matches('.').to_ascii_lowercase();
        if !domain.is_ascii() {
            return Err(bad(format!("`{raw}`: write the domain in punycode (xn--)")));
        }
        let labels: Vec<&str> = domain.split('.').collect();
        if domain.len() > 253 || labels.len() < 2 || !labels.iter().all(|l| valid_label(l)) {
            return Err(bad(format!(
                "`{raw}` is not a domain like `client.org` or `*.client.org`"
            )));
        }
        Ok(Self { domain, subdomains })
    }
}

impl fmt::Display for DomainRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.subdomains {
            write!(f, "*.{}", self.domain)
        } else {
            f.write_str(&self.domain)
        }
    }
}

/// What separates the entries of a stored list.
pub(super) const SEPARATORS: [char; 3] = [',', '\n', '\r'];

/// Split a stored list on commas and newlines, dropping blanks.
pub(super) fn items(s: &str) -> impl Iterator<Item = &str> {
    s.split(SEPARATORS).map(str::trim).filter(|i| !i.is_empty())
}

/// A comma or newline separated list of [`DomainRule`]s.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DomainList(Vec<DomainRule>);

impl DomainList {
    /// A stored column: blank or NULL is no rule (`None`).
    ///
    /// # Errors
    /// The first entry that is not a domain rule.
    pub fn parse_opt(s: Option<&str>) -> Result<Option<Self>, PolicyError> {
        match s.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(s) => s.parse().map(Some),
        }
    }

    /// The first rule covering `host`.
    #[must_use]
    pub fn find(&self, host: &str) -> Option<&DomainRule> {
        self.0.iter().find(|r| r.matches(host))
    }

    #[must_use]
    pub fn rules(&self) -> &[DomainRule] {
        &self.0
    }
}

impl FromStr for DomainList {
    type Err = PolicyError;

    fn from_str(s: &str) -> Result<Self, PolicyError> {
        let mut out: Vec<DomainRule> = Vec::new();
        for item in items(s) {
            let rule: DomainRule = item.parse()?;
            if !out.contains(&rule) {
                out.push(rule);
            }
        }
        Ok(Self(out))
    }
}

impl fmt::Display for DomainList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, r) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{r}")?;
        }
        Ok(())
    }
}

/// A list of opaque ids, e.g. Microsoft directory ids. Compared ASCII-case-blind.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TokenList(Vec<String>);

impl TokenList {
    /// A stored column: blank or NULL is no rule (`None`).
    ///
    /// # Errors
    /// An entry with characters other than letters, digits, `-`, `_` and `.`.
    pub fn parse_opt(s: Option<&str>) -> Result<Option<Self>, PolicyError> {
        match s.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(s) => s.parse().map(Some),
        }
    }

    #[must_use]
    pub fn contains(&self, token: &str) -> bool {
        self.0.iter().any(|t| t.eq_ignore_ascii_case(token))
    }
}

impl FromStr for TokenList {
    type Err = PolicyError;

    fn from_str(s: &str) -> Result<Self, PolicyError> {
        let mut out: Vec<String> = Vec::new();
        for item in items(s) {
            if item.len() > 128
                || !item
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(bad(format!("`{item}` is not a valid id")));
            }
            let t = item.to_ascii_lowercase();
            if !out.contains(&t) {
                out.push(t);
            }
        }
        Ok(Self(out))
    }
}

impl fmt::Display for TokenList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join(", "))
    }
}

/// One sign-in page a provider row can be offered on: `tenant_admin`,
/// `member`, `admin` or a name an app picks, `[a-z][a-z0-9_]{0,31}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct LoginPage(&'static str);

impl LoginPage {
    /// The tenant admin login.
    pub const TENANT_ADMIN: Self = Self("tenant_admin");
    /// The member login ([`crate::tenancy::member_auth`]).
    pub const MEMBER: Self = Self("member");
    /// The bare (operator-less) admin login.
    pub const ADMIN: Self = Self("admin");

    /// A page an app names, e.g. `"portal"`.
    ///
    /// # Errors
    /// A name outside `[a-z][a-z0-9_]{0,31}`.
    pub fn new(name: &'static str) -> Result<Self, PolicyError> {
        if Self::valid(name) {
            Ok(Self(name))
        } else {
            Err(bad(format!(
                "`{name}` is not a page name: a-z first, then a-z, 0-9 or `_`, at most 32"
            )))
        }
    }

    /// The page's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }

    fn valid(name: &str) -> bool {
        let b = name.as_bytes();
        (1..=32).contains(&b.len())
            && b[0].is_ascii_lowercase()
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
    }
}

impl fmt::Display for LoginPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// The sign-in pages a provider row is offered on, as stored: a comma list
/// of [`LoginPage`] names. No list: every page.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoginPages(Option<TokenList>);

impl LoginPages {
    /// Every page.
    #[must_use]
    pub fn all() -> Self {
        Self(None)
    }

    /// No page: a row whose list cannot be read is offered nowhere.
    #[must_use]
    pub fn none() -> Self {
        Self(Some(TokenList::default()))
    }

    /// A stored column: blank or NULL is every page. Reads any list an
    /// earlier form saved; [`Self::parse_names`] checks what a form writes.
    ///
    /// # Errors
    /// A name with characters other than letters, digits, `-`, `_` and `.`.
    pub fn parse_opt(s: Option<&str>) -> Result<Self, PolicyError> {
        TokenList::parse_opt(s).map(Self)
    }

    /// A list a form writes: every name a valid [`LoginPage`] name.
    ///
    /// # Errors
    /// A name [`LoginPage::new`] refuses.
    pub fn parse_names(s: Option<&str>) -> Result<Self, PolicyError> {
        let pages = Self::parse_opt(s)?;
        for name in pages.names().unwrap_or_default() {
            if !LoginPage::valid(name) {
                return Err(bad(format!(
                    "`{name}` is not a page name: a-z first, then a-z, 0-9 or `_`, at most 32"
                )));
            }
        }
        Ok(pages)
    }

    /// Whether the row is offered on `page`.
    #[must_use]
    pub fn serves(&self, page: LoginPage) -> bool {
        self.serves_name(page.as_str())
    }

    /// [`Self::serves`] for a page named in a signed token.
    pub(crate) fn serves_name(&self, page: &str) -> bool {
        self.0.as_ref().is_none_or(|l| l.contains(page))
    }

    /// The pages both lists serve: a layer can only narrow.
    #[must_use]
    pub fn narrow(&self, other: &Self) -> Self {
        match (&self.0, &other.0) {
            (None, o) => Self(o.clone()),
            (s, None) => Self(s.clone()),
            (Some(a), Some(b)) => Self(Some(TokenList(
                a.0.iter().filter(|t| b.contains(t)).cloned().collect(),
            ))),
        }
    }

    /// The names, or `None` for every page.
    #[must_use]
    pub fn names(&self) -> Option<&[String]> {
        self.0.as_ref().map(|l| l.0.as_slice())
    }
}

/// An email address, ASCII-lowercased, with exactly one `@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailAddr(String);

impl EmailAddr {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The part after `@`.
    #[must_use]
    pub fn domain(&self) -> &str {
        self.0.rsplit_once('@').map_or("", |(_, d)| d)
    }

    /// The part before `@`.
    #[must_use]
    pub fn local(&self) -> &str {
        self.0.rsplit_once('@').map_or("", |(l, _)| l)
    }
}

impl FromStr for EmailAddr {
    type Err = PolicyError;

    fn from_str(s: &str) -> Result<Self, PolicyError> {
        let s = s.trim();
        match s.split_once('@') {
            Some((local, domain))
                if !local.is_empty()
                    && !domain.is_empty()
                    && !domain.contains('@')
                    && !s.chars().any(char::is_whitespace) =>
            {
                Ok(Self(s.to_ascii_lowercase()))
            }
            _ => Err(bad(format!("`{s}` is not an email address"))),
        }
    }
}

impl fmt::Display for EmailAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<UnsavedRow> for PolicyError {
    fn from(e: UnsavedRow) -> Self {
        Self(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No list serves every page; a list serves its names, any ASCII case;
    /// narrowing keeps only what both serve.
    #[test]
    fn login_pages_serve_and_narrow() {
        let page = |n| LoginPage::new(n).unwrap();
        let all = LoginPages::parse_opt(None).unwrap();
        assert_eq!(all, LoginPages::parse_opt(Some("  ")).unwrap());
        assert!(all.serves(LoginPage::MEMBER) && all.serves(page("anything")));
        let staff = LoginPages::parse_opt(Some("Staff, member")).unwrap();
        assert!(staff.serves(page("staff")) && staff.serves(LoginPage::MEMBER));
        assert!(!staff.serves(page("portal")));
        assert_eq!(staff.names().unwrap(), ["staff", "member"]);
        let member = LoginPages::parse_opt(Some("member\nportal")).unwrap();
        assert_eq!(staff.narrow(&member).names().unwrap(), ["member"]);
        assert_eq!(all.narrow(&member), member);
        assert_eq!(member.narrow(&all), member);
        assert!(!LoginPages::none().serves(LoginPage::MEMBER));
        assert!(LoginPages::parse_opt(Some("not a name!")).is_err());
    }

    /// A stored name an earlier form allowed still reads; a form may only
    /// write page names.
    #[test]
    fn page_names_are_checked_on_write_only() {
        assert!(LoginPages::parse_opt(Some("my-page, a.b")).is_ok());
        assert!(LoginPages::parse_names(Some("my-page")).is_err());
        assert!(LoginPages::parse_names(Some("portal, tenant_admin")).is_ok());
        for bad in ["", "Portal", "1st", "a-b", &*"x".repeat(33)] {
            assert!(!LoginPage::valid(bad), "{bad}");
        }
        assert_eq!(LoginPage::new("portal").unwrap().as_str(), "portal");
    }

    fn rule(s: &str) -> DomainRule {
        s.parse().unwrap()
    }

    #[test]
    fn domain_rules_match_whole_labels() {
        let apex = rule("client.org");
        let sub = rule("*.client.org");
        let table = [
            ("client.org", true, false),
            ("CLIENT.org.", true, false),
            ("eu.client.org", false, true),
            ("a.eu.client.org", false, true),
            ("evilclient.org", false, false),
            ("client.org.evil.com", false, false),
            ("xclient.org", false, false),
            (".client.org", false, false),
            ("org", false, false),
        ];
        for (host, by_apex, by_sub) in table {
            assert_eq!(apex.matches(host), by_apex, "client.org vs {host}");
            assert_eq!(sub.matches(host), by_sub, "*.client.org vs {host}");
        }
    }

    #[test]
    fn domain_rules_refuse_what_is_not_a_domain() {
        for bad in [
            "*",
            "*.",
            "org",
            "*.org",
            "a@b.org",
            "client .org",
            "cli*nt.org",
            "-a.org",
            "a-.org",
            "a..org",
            "münchen.de",
            "",
            ".",
            "*.*.org",
        ] {
            assert!(bad.parse::<DomainRule>().is_err(), "{bad:?} parsed");
        }
        assert_eq!(rule(" Client.ORG. ").to_string(), "client.org");
        assert_eq!(
            rule("*.xn--mnchen-3ya.de").to_string(),
            "*.xn--mnchen-3ya.de"
        );
    }

    #[test]
    fn lists_normalise_and_refuse_a_bad_entry() {
        let l: DomainList = "Client.org,\n *.client.org ,client.org,".parse().unwrap();
        assert_eq!(l.to_string(), "client.org, *.client.org");
        assert!("client.org, gmail".parse::<DomainList>().is_err());
        assert_eq!(DomainList::parse_opt(Some("  ")).unwrap(), None);
        assert_eq!(DomainList::parse_opt(None).unwrap(), None);
        let t: TokenList = "ABC-1, abc-1\n9f2".parse().unwrap();
        assert_eq!(t.to_string(), "abc-1, 9f2");
        assert!(t.contains("ABC-1"));
        assert!("a b".parse::<TokenList>().is_err());
    }

    #[test]
    fn email_addr_lowercases_and_splits() {
        let e: EmailAddr = "Ann@Client.ORG".parse().unwrap();
        assert_eq!((e.local(), e.domain()), ("ann", "client.org"));
        for bad in ["ann", "@x.org", "ann@", "a@b@c", "a b@c.org"] {
            assert!(bad.parse::<EmailAddr>().is_err(), "{bad}");
        }
    }
}
