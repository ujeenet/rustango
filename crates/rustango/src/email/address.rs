//! A port of the mailbox check `lettre` 0.11.26 runs (`Mailbox::from_str`):
//! its RFC 2822 parser, then the `email_address` local-part and domain
//! rules, address literals and the IDNA retry. Lets the mail doubles refuse
//! what `SmtpMailer` refuses in builds without `email-smtp`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The local part and domain of `input` when lettre would parse it as a `Mailbox`.
pub(super) fn mailbox(input: &str) -> Option<(String, String)> {
    let s = input.trim_start_matches(char::is_whitespace);
    // nom's `alt`: the first branch that parses wins, no backtracking after.
    let ((user, domain), rest) = name_addr(s).or_else(|| addr_spec(s))?;
    let ok = rest.trim_start_matches(char::is_whitespace).is_empty()
        && valid_user(&user)
        && valid_domain(&domain);
    ok.then_some((user, domain))
}

/// `true` when lettre would parse `input` as a bare `Address`.
#[cfg(any(feature = "forms", all(test, feature = "email-smtp")))]
pub(super) fn is_address(input: &str) -> bool {
    input
        .rsplit_once('@')
        .is_some_and(|(user, domain)| valid_user(user) && valid_domain(domain))
}

type Parsed<'a, T> = Option<(T, &'a str)>;

fn skip_fws(s: &str) -> &str {
    s.trim_start_matches([' ', '\t'])
}

fn is_ascii_atext(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`{|}~".contains(c)
}

fn is_parser_atext(c: char) -> bool {
    is_ascii_atext(c) || c.len_utf8() > 1
}

/// `[CFWS] 1*atext`, the leading space dropped.
fn atom(s: &str) -> Parsed<'_, String> {
    let s = skip_fws(s);
    let end = s.find(|c| !is_parser_atext(c)).unwrap_or(s.len());
    (end > 0).then(|| (s[..end].to_owned(), &s[end..]))
}

/// `[CFWS] 1*atext *("." 1*atext)`.
fn dot_atom(s: &str) -> Parsed<'_, String> {
    let s = skip_fws(s);
    let (_, mut rest) = atom_text(s)?;
    while let Some(after) = rest.strip_prefix('.') {
        match atom_text(after) {
            Some((_, r)) => rest = r,
            None => break,
        }
    }
    let len = s.len() - rest.len();
    Some((s[..len].to_owned(), rest))
}

fn atom_text(s: &str) -> Parsed<'_, ()> {
    let end = s.find(|c| !is_parser_atext(c)).unwrap_or(s.len());
    (end > 0).then(|| ((), &s[end..]))
}

/// `DQUOTE *([FWS] qcontent) [FWS] DQUOTE`, unescaped; a run of white
/// space keeps its first character.
fn quoted_string(s: &str) -> Parsed<'_, String> {
    let mut rest = s.strip_prefix('"')?;
    let mut out = String::new();
    loop {
        let after_ws = skip_fws(rest);
        let mut chars = after_ws.chars();
        let qcontent = match chars.next() {
            Some(c) if matches!(c as u32, 33 | 35..=91 | 93..=126 | 1..=8 | 11 | 12 | 14..=31 | 127) => {
                Some(c)
            }
            Some('\\') => chars
                .next()
                .filter(|c| matches!(*c as u32, 1..=9 | 11 | 12 | 14..=127)),
            Some(c) if c.len_utf8() > 1 => Some(c),
            _ => None,
        };
        let Some(c) = qcontent else { break };
        if let Some(ws) = rest.chars().next().filter(|_| after_ws.len() < rest.len()) {
            out.push(ws);
        }
        out.push(c);
        rest = chars.as_str();
    }
    let rest = skip_fws(rest).strip_prefix('"')?;
    Some((out, rest))
}

/// `atom / quoted-string`.
fn word(s: &str) -> Parsed<'_, ()> {
    quoted_string(s)
        .map(|(_, r)| ((), r))
        .or_else(|| atom(s).map(|(_, r)| ((), r)))
}

/// `word *([FWS] (word / "."))`, lettre's display name.
fn phrase(s: &str) -> Parsed<'_, ()> {
    let (_, mut rest) = word(s)?;
    loop {
        let next = skip_fws(rest);
        match word(next).or_else(|| next.strip_prefix('.').map(|r| ((), r))) {
            Some((_, r)) => rest = r,
            None => return Some(((), rest)),
        }
    }
}

/// `[display-name] [CFWS] "<" addr-spec ">" [CFWS]`.
fn name_addr(s: &str) -> Parsed<'_, (String, String)> {
    let s = phrase(s).map_or(s, |(_, r)| r);
    let rest = skip_fws(s).strip_prefix('<')?;
    let (addr, rest) = addr_spec(rest)?;
    Some((addr, skip_fws(rest.strip_prefix('>')?)))
}

/// `local-part "@" domain`. A quoted local part is kept as written, quotes
/// included, as `Address` reads it.
fn addr_spec(s: &str) -> Parsed<'_, (String, String)> {
    let (user, rest) = dot_atom(s).or_else(|| {
        let t = skip_fws(s);
        let (_, rest) = quoted_string(t)?;
        Some((t[..t.len() - rest.len()].to_owned(), rest))
    })?;
    let rest = rest.strip_prefix('@')?;
    let (domain, rest) = ipv6_address(rest)
        .or_else(|| dot_atom(rest))
        .or_else(|| domain_literal(rest))?;
    Some(((user, domain), rest))
}

/// A bare IPv6 address, which lettre tries before a dot-atom.
fn ipv6_address(s: &str) -> Parsed<'_, String> {
    let s = skip_fws(s);
    let end = s
        .find(|c: char| !(c.is_ascii_hexdigit() || c == ':' || c == '.'))
        .unwrap_or(s.len());
    s[..end]
        .parse::<Ipv6Addr>()
        .is_ok()
        .then(|| (s[..end].to_owned(), &s[end..]))
}

/// `[CFWS] "[" *dtext "]"`, kept as written; dtext takes any non-ASCII.
fn domain_literal(s: &str) -> Parsed<'_, String> {
    let s = skip_fws(s);
    let inner = s.strip_prefix('[')?;
    let end = inner
        .find(|c: char| !(matches!(c as u32, 33..=90 | 94..=126) || !c.is_ascii()))
        .unwrap_or(inner.len());
    let rest = inner[end..].strip_prefix(']')?;
    Some((s[..end + 2].to_owned(), rest))
}

// ---- `email_address` 0.2 rules, as lettre's `Address::new` applies them.

fn is_atext(c: char) -> bool {
    c.is_alphanumeric() || "!#$%&'*+-/=?^_`{|}~".contains(c) || is_utf8_non_ascii(c)
}

/// `email_address` tests the code point's bytes, not its UTF-8 form.
fn is_utf8_non_ascii(c: char) -> bool {
    matches!(
        (c as u32).to_be_bytes(),
        [0x00, 0x00, 0xC2..=0xDF, 0x80..=0xBF]
    )
}

fn is_atom(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_atext)
}

/// White space or a control character outside ASCII: lettre refuses them in
/// an address, which `email_address` stops doing after 0.2.9.
fn is_non_ascii_space_or_control(c: char) -> bool {
    !c.is_ascii() && (c.is_whitespace() || c.is_control())
}

fn valid_user(user: &str) -> bool {
    if user.is_empty() || user.len() > 64 || user.contains(is_non_ascii_space_or_control) {
        return false;
    }
    if user.len() > 2 && user.starts_with('"') && user.ends_with('"') {
        return is_qcontent(&user[1..user.len() - 1]);
    }
    if user.starts_with('"') && user.ends_with('"') {
        return false;
    }
    user.split('.').all(is_atom)
}

fn is_qcontent(s: &str) -> bool {
    let qtext = |c: char| {
        c == '\x21'
            || ('\x23'..='\x5B').contains(&c)
            || ('\x5D'..='\x7E').contains(&c)
            || is_utf8_non_ascii(c)
    };
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        let ok = if c == '\\' {
            chars.next().is_some_and(|c| ('\x21'..='\x7E').contains(&c))
        } else {
            c == ' ' || c == '\t' || qtext(c)
        };
        if !ok {
            return false;
        }
    }
    true
}

/// Length and ASCII checks run on the domain as given, before the mapping
/// can drop characters; a mapped domain must stay a host name.
fn valid_domain(domain: &str) -> bool {
    if domain.len() > 254 || domain.contains(is_non_ascii_space_or_control) {
        return false;
    }
    valid_ascii_domain(domain)
        || !domain.contains(|c: char| c.is_ascii() && c != '.' && !is_ascii_atext(c))
            && idna::domain_to_ascii(domain).is_ok_and(|ascii| {
                is_host_name(&ascii) && !ascii.starts_with('[') && ascii.parse::<IpAddr>().is_err()
            })
}

/// A host name, an IP, or an IP literal (`[IPv4]`, `[IPv6:…]`, `[v6]`).
fn valid_ascii_domain(domain: &str) -> bool {
    if !domain.is_ascii() {
        return false;
    }
    if let Some(lit) = domain.strip_prefix('[').and_then(|d| d.strip_suffix(']')) {
        let v6 = match lit.split_at_checked("IPv6:".len()) {
            Some((tag, ip)) if tag.eq_ignore_ascii_case("IPv6:") => ip,
            _ => lit,
        };
        return lit.parse::<Ipv4Addr>().is_ok() || v6.parse::<Ipv6Addr>().is_ok();
    }
    is_host_name(domain) || domain.parse::<IpAddr>().is_ok()
}

/// `email_address`'s domain rule; its literal branch never decides here.
fn is_host_name(domain: &str) -> bool {
    !domain.is_empty()
        && domain.len() <= 254
        && domain.split('.').all(|l| {
            l.starts_with(char::is_alphanumeric)
                && l.ends_with(char::is_alphanumeric)
                && l.len() <= 63
                && is_atom(l)
        })
}
