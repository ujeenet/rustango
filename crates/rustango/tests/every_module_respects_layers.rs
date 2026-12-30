//! Every root module depends only on its own layer or the ones below.
//!
//! Layers, lowest first: L0 leaf utilities, L1 the ORM, L2 services
//! (cache, email, jobs, storage, i18n), L3 the web layer (http,
//! middleware, auth, forms, api, templates), L4 the app layer (admin,
//! tenancy, sso, server, manage, mcp). Each root module has one layer in
//! [`LAYERS`]; a reference to a higher layer must be listed, with a
//! reason, in `tests/fixtures/module_layers_allowlist.txt`. A listed edge
//! that is gone fails too, so the list only shrinks.
//!
//! Source text is scanned, not the compiled crate, so the result is the
//! same under every feature combination. Test-only code is skipped:
//! `#[cfg(test)]` items, files they declare, and `*_tests.rs`. Paths are
//! read from `crate::x`, `use crate::{a, b::c}`, `$crate::x`,
//! `rustango::x` and `super::` chains that reach the crate root.
//! Not seen: paths inside derive output and `lib.rs` itself.
//!
//! A module moved under a group in [`GROUPS`], or folded into another
//! root, is its own unit, `group::name` (`src/<group>/<name>`), so a
//! group root never swallows leaves of a lower layer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Root modules whose children are units of their own.
const GROUPS: &[&str] = &[
    "testkit",
    "text",
    "crypto",
    "middleware",
    "http",
    "templates",
    "api",
    "orm",
    "auth",
];

/// Units that live under a root outside [`GROUPS`], so the root is a group too.
const MOVED_CHILDREN: &[&str] = &[
    "core::tenant",
    "core::validators",
    "core::task_context",
    "core::clock",
    "error::body",
    "manage::migrate",
    "cache::fragment",
    "cache::page",
    "cache::feature_flags",
    "cache::distributed_lock",
    "email::jobs",
    "email::mailable",
    "email::templates",
    "jobs::webhook_delivery",
    "query::list_params",
    "i18n::set_language",
    "server::docs_link",
    "server::shutdown",
    "server::welcome",
    "storage::uploads",
    "tenancy::extractors",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    /// Leaf utilities: text, crypto, config.
    L0,
    /// ORM: core, sql, query, migrate and the ORM extras.
    L1,
    /// Services: cache, email, jobs, storage, media, i18n.
    L2,
    /// Web: http, middleware, auth, forms, api, templates.
    L3,
    /// App: admin, tenancy, sso, server, manage, mcp, testkit.
    L4,
}
use Layer::*;

/// One layer per root module of `src/lib.rs`, grouped by the 1.0 tree.
const LAYERS: &[(&str, Layer)] = &[
    ("auth", L3),
    ("orm", L1),
    ("api", L3),
    ("templates", L3),
    // shared theme: tokens, fonts, CSS for every built-in page
    ("styles", L3),
    // text
    ("text", L0),
    ("text::numberformat", L0),
    ("text::timesince", L0),
    ("text::dateformat", L0),
    ("text::tera_adapter", L0),
    ("text::dateparse", L0),
    ("text::dates", L0),
    // raw sqlx entry points for tests; names nothing in the crate
    ("testkit::sql", L0),
    ("testkit::secrets", L0),
    ("text::json", L0),
    ("text::http_date", L0),
    ("text::base36", L0),
    ("text::base62", L0),
    ("text::lorem", L0),
    ("text::csv", L0),
    // crypto
    ("crypto", L0),
    ("crypto::internal", L0),
    ("crypto::signing", L0),
    ("crypto::signed_url", L0),
    ("crypto::secrets", L0),
    ("crypto::sealed", L0),
    ("crypto::random", L0),
    ("crypto::aead", L0),
    ("hex", L0),
    ("secret_keys", L0),
    // config, logging, private leaf helpers
    ("config", L0),
    ("env", L0),
    ("weak_store", L0),
    ("logging", L0),
    ("observe", L0),
    ("text_file", L0),
    ("private_file", L0),
    ("panic_guard", L0),
    ("backoff", L0),
    ("token_slot", L0),
    ("serve_core", L0),
    ("azure", L0),
    ("cidr", L0),
    ("boot_slot", L0),
    // leaf seams the ORM and auth use (path in http, layer L0)
    ("http::url_codec", L0),
    ("http::local_path", L0),
    ("http::qvalue", L0),
    ("core::clock", L0),
    // leaves ranked by their deps, not their group
    ("server::shutdown", L0),
    ("server::docs_link", L0),
    ("http::body", L0),
    ("http::cookies", L0),
    ("http::vary", L0),
    ("http::urls", L0),
    ("http::outbound", L0),
    ("http::reqwest", L0),
    ("http::webhook", L0),
    ("auth::login_field", L0),
    ("auth::api_key_id", L0),
    // opaque error bodies; reads env vars only
    ("error::body", L0),
    // ORM heart
    ("core", L1),
    ("sql", L1),
    ("query", L1),
    ("migrate", L1),
    ("cli_args", L1),
    ("cli_verbs", L1),
    // orm::
    ("orm::audit", L1),
    ("orm::contenttypes", L1),
    ("orm::soft_delete", L1),
    ("orm::composite_pk", L1),
    ("orm::inheritance", L1),
    ("orm::manager", L1),
    ("orm::casts", L1),
    ("orm::prunable", L1),
    ("orm::fixtures", L1),
    ("orm::databases", L1),
    ("orm::signals", L1),
    ("orm::shortcuts", L1),
    ("core::validators", L1),
    // macros emit `list_params`
    ("query::list_params", L1),
    // snapshots audit/signals task-locals for spawned work; not a leaf
    ("core::task_context", L1),
    // tenant context types the cache, sessions and auth key on
    ("core::tenant", L1),
    // task-locals that core::task_context snapshots
    ("testkit::settings", L1),
    ("middleware::tenant_log", L1),
    // services
    ("cache", L2),
    ("cache::fragment", L2),
    ("cache::feature_flags", L2),
    ("cache::distributed_lock", L2),
    ("email", L2),
    ("email::jobs", L2),
    ("notifications", L2),
    ("events", L2),
    ("jobs", L2),
    ("scheduler", L2),
    ("jobs::webhook_delivery", L2),
    ("storage", L2),
    ("storage::uploads", L2),
    ("file_name", L2),
    ("i18n", L2),
    // a route with a form, a cookie and an error page
    ("i18n::set_language", L3),
    // forms, api::
    // media ships an axum router with auth checks
    ("media", L3),
    ("forms", L3),
    ("api::serializer", L3),
    ("api::openapi", L3),
    ("api::jsonapi", L3),
    ("api::api_version", L3),
    ("api::pagination", L3),
    ("auth::access", L3),
    ("api::viewset", L3),
    // what the `rustango-dynmodels` crate stands on
    ("__dynmodels", L3),
    ("fk_target", L3),
    // auth::
    ("auth::passwords", L3),
    ("auth::subject", L3),
    ("auth::password_hashers", L3),
    ("auth::password_validators", L3),
    ("auth::jwt", L3),
    ("auth::jwks", L3),
    ("auth::jti_store", L3),
    ("auth::totp", L3),
    ("auth::passkey", L3),
    ("auth::hmac_auth", L3),
    ("auth::api_keys", L3),
    ("auth::bearer", L3),
    ("auth::basic", L3),
    ("auth::account_audit", L3),
    ("auth::decorators", L3),
    ("auth::flows", L3),
    ("auth::permissions", L3),
    ("auth::grants", L3),
    ("auth::principal", L3),
    ("auth::user", L3),
    ("auth::object_permissions", L3),
    ("auth::account_lockout", L3),
    ("auth::login_throttle", L3),
    ("auth::oauth2", L3),
    ("auth::signed_cookie", L3),
    ("auth::session_store", L3),
    // http::
    ("http", L3),
    ("http::error_pages", L3),
    ("http::api_errors", L3),
    ("http::problem_details", L3),
    ("http::error_format", L3),
    ("http::extract", L3),
    ("http::content_negotiation", L3),
    ("http::methods", L3),
    ("http::query_string", L3),
    ("http::params", L3),
    ("http::shortcuts", L3),
    ("http::redirects", L3),
    ("http::csv_response", L3),
    ("http::messages", L3),
    ("http::sse", L3),
    ("http::ws", L3),
    ("http::http_client", L3),
    ("http::static_files", L3),
    ("http::health", L3),
    // middleware::
    ("middleware", L3),
    ("middleware::cors", L3),
    ("middleware::rate_limit", L3),
    ("middleware::rate_limit_cache", L3),
    ("middleware::request_id", L3),
    ("middleware::ip_filter", L3),
    ("middleware::host_validation", L3),
    ("middleware::ssl_redirect", L3),
    ("middleware::body_limit", L3),
    ("middleware::request_timeout", L3),
    ("middleware::atomic_request", L3),
    ("middleware::real_ip", L3),
    ("middleware::maintenance", L3),
    ("middleware::trailing_slash", L3),
    ("middleware::method_override", L3),
    ("middleware::security_headers", L3),
    ("middleware::csp_nonce", L3),
    ("middleware::compression", L3),
    ("middleware::etag", L3),
    ("middleware::access_log", L3),
    ("middleware::tracing_layer", L3),
    ("middleware::server_timing", L3),
    ("middleware::after", L3),
    ("middleware::gate", L3),
    ("cache::page", L3),
    ("metrics", L3),
    // templates::
    ("templates::views", L3),
    ("templates::debug", L3),
    ("templates::context_processors", L3),
    ("templates::extensions", L3),
    ("templates::default_filters", L3),
    ("templates::humanize", L3),
    ("templates::sitemaps", L3),
    ("templates::syndication", L3),
    ("templates::flatpages", L3),
    ("email::templates", L3),
    // renders through email::templates
    ("email::mailable", L3),
    // app layer
    ("admin", L4),
    ("tenancy", L4),
    ("tenancy::extractors", L4),
    ("auth::sso", L4),
    ("mcp", L4),
    ("server", L4),
    ("server::welcome", L4),
    ("manage", L4),
    ("manage::migrate", L4),
    ("manage_interactive", L4),
    ("dbshell", L4),
    // `RustangoError` has a `From` impl for every framework error.
    ("error", L4),
    // middleware that reads admin or tenancy state
    ("middleware::debug_panel", L4),
    ("middleware::livereload", L4),
    ("middleware::idempotency", L4),
    // testkit::
    // documentation only: the card examples may use every layer
    ("agent_cards", L4),
    ("testkit", L4),
    ("testkit::support", L4),
    ("testkit::matrix", L4),
    ("testkit::tracing_capture", L4),
    ("testkit::client", L4),
    ("testkit::server", L4),
    ("testkit::assertions", L4),
    ("testkit::filter", L4),
    ("testkit::data", L4),
    ("testkit::factory", L4),
    ("testkit::db", L4),
    ("testkit::two_tenants", L4),
];

const ALLOWLIST: &str = "tests/fixtures/module_layers_allowlist.txt";

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Blank comments, string and char literals, keeping every newline, so
/// prose and SQL text are never read as paths.
fn strip(src: &str) -> String {
    let c: Vec<char> = src.chars().collect();
    let n = c.len();
    let mut out = String::with_capacity(src.len());
    let blank = |out: &mut String, s: &[char]| {
        for ch in s {
            out.push(if *ch == '\n' { '\n' } else { ' ' });
        }
    };
    let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
    let mut i = 0;
    while i < n {
        if c[i] == '/' && c.get(i + 1) == Some(&'/') {
            let mut j = i;
            while j < n && c[j] != '\n' {
                j += 1;
            }
            blank(&mut out, &c[i..j]);
            i = j;
        } else if c[i] == '/' && c.get(i + 1) == Some(&'*') {
            let (mut j, mut depth) = (i, 0usize);
            while j < n {
                if c[j] == '/' && c.get(j + 1) == Some(&'*') {
                    depth += 1;
                    j += 2;
                } else if c[j] == '*' && c.get(j + 1) == Some(&'/') {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            let j = j.min(n);
            blank(&mut out, &c[i..j]);
            i = j;
        } else if (c[i] == 'r' || (c[i] == 'b' && c.get(i + 1) == Some(&'r')))
            && (i == 0 || !ident(c[i - 1]))
            && {
                let mut k = i + if c[i] == 'b' { 2 } else { 1 };
                while k < n && c[k] == '#' {
                    k += 1;
                }
                k < n && c[k] == '"'
            }
        {
            // Raw string: r"…", r#"…"#, br"…".
            let mut k = i + if c[i] == 'b' { 2 } else { 1 };
            let mut hashes = 0;
            while c[k] == '#' {
                hashes += 1;
                k += 1;
            }
            k += 1;
            let mut j = k;
            while j < n {
                if c[j] == '"' && (0..hashes).all(|h| c.get(j + 1 + h) == Some(&'#')) {
                    j += 1 + hashes;
                    break;
                }
                j += 1;
            }
            let j = j.min(n);
            blank(&mut out, &c[i..j]);
            i = j;
        } else if c[i] == '"' {
            let mut j = i + 1;
            while j < n && c[j] != '"' {
                j += if c[j] == '\\' { 2 } else { 1 };
            }
            let j = (j + 1).min(n);
            blank(&mut out, &c[i..j]);
            i = j;
        } else if c[i] == '\'' {
            // A char literal; a lifetime has no closing quote.
            let end = if c.get(i + 1) == Some(&'\\') {
                (i + 2..n.min(i + 12)).find(|&j| c[j] == '\'')
            } else if c.get(i + 2) == Some(&'\'') {
                Some(i + 2)
            } else {
                None
            };
            match end {
                Some(e) => {
                    blank(&mut out, &c[i..=e]);
                    i = e + 1;
                }
                None => {
                    out.push('\'');
                    i += 1;
                }
            }
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

/// Byte offset just past the item that starts at `from`: its `;` or
/// its closing brace, whichever comes first at depth 0.
fn item_end(s: &[u8], from: usize) -> usize {
    let mut depth = 0i32;
    let mut j = from;
    while j < s.len() {
        match s[j] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            }
            b';' if depth == 0 => return j + 1,
            _ => {}
        }
        j += 1;
    }
    s.len()
}

fn skip_ws(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && s[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn read_ident(s: &[u8], i: usize) -> Option<&str> {
    let mut j = i;
    while j < s.len() && (s[j].is_ascii_alphanumeric() || s[j] == b'_') {
        j += 1;
    }
    (j > i).then(|| std::str::from_utf8(&s[i..j]).expect("ascii"))
}

/// `f` is a skipped test-only file, or sits below a skipped module directory.
fn is_skipped(skipped: &BTreeSet<PathBuf>, f: &std::path::Path) -> bool {
    skipped.iter().any(|s| f == s || f.starts_with(s))
}

/// Is this attribute body (between `#[cfg(` and `)]`) test-only?
fn test_only_cfg(cfg: &str) -> bool {
    let cfg = cfg.trim();
    cfg == "test" || (cfg.starts_with("all(") && cfg[4..].trim_start().starts_with("test"))
}

/// Blank every `#[cfg(test)]` item; returns the names of
/// `#[cfg(test)] mod x;` declarations so their files are skipped.
fn drop_test_items(s: &str) -> (String, Vec<String>) {
    let mut b = s.as_bytes().to_vec();
    let mut test_mods = Vec::new();
    let mut i = 0;
    while let Some(off) = s[i..].find("#[cfg(") {
        let start = i + off;
        let body_start = start + "#[cfg(".len();
        // Nested parens: find the `)` that closes this attribute.
        let mut depth = 1i32;
        let mut k = body_start;
        let sb = s.as_bytes();
        while k < sb.len() && depth > 0 {
            match sb[k] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            k += 1;
        }
        let body = &s[body_start..k.saturating_sub(1).max(body_start)];
        let attr_end = (k + 1).min(s.len());
        if !test_only_cfg(body) {
            i = attr_end;
            continue;
        }
        // Skip further attributes, then read the item.
        let mut j = skip_ws(sb, attr_end);
        while sb.get(j) == Some(&b'#') {
            j = s[j..].find(']').map_or(sb.len(), |e| j + e + 1);
            j = skip_ws(sb, j);
        }
        let item = &s[j..];
        let rest = item
            .strip_prefix("pub(crate) ")
            .or_else(|| item.strip_prefix("pub "))
            .unwrap_or(item)
            .trim_start();
        if let Some(r) = rest.strip_prefix("mod ") {
            let r = r.trim_start();
            if let Some(name) = read_ident(r.as_bytes(), 0) {
                if r[name.len()..].trim_start().starts_with(';') {
                    test_mods.push(name.to_owned());
                }
            }
        }
        let end = item_end(sb, j);
        for x in &mut b[start..end] {
            if *x != b'\n' {
                *x = b' ';
            }
        }
        i = end;
    }
    (
        String::from_utf8(b).expect("ascii blanks keep utf-8"),
        test_mods,
    )
}

/// What a path can name: root modules, children of a group and root re-exports.
#[derive(Default)]
struct Tree {
    roots: BTreeSet<String>,
    children: BTreeSet<String>,
    reexports: BTreeMap<String, String>,
}

impl Tree {
    /// A group root, or a root that a moved unit was folded into.
    fn is_group(&self, name: &str) -> bool {
        self.roots.contains(name)
            && (GROUPS.contains(&name)
                || MOVED_CHILDREN
                    .iter()
                    .any(|c| c.split("::").next() == Some(name)))
    }

    /// `group::name` if that is a unit, else the group itself.
    fn child_or(&self, group: &str, name: &str) -> String {
        let child = format!("{group}::{name}");
        if self.children.contains(&child) {
            child
        } else {
            group.to_owned()
        }
    }

    /// Units named by a path whose first segment is `name`; `after` is
    /// the offset in `b` just past it.
    fn units(&self, b: &[u8], name: &str, after: usize, out: &mut Vec<String>) {
        if self.is_group(name) {
            let k = skip_ws(b, after);
            if b[k..].starts_with(b"::") {
                let k = skip_ws(b, k + 2);
                if b.get(k) == Some(&b'{') {
                    let heads = group_heads(&b[k + 1..]);
                    if heads.is_empty() {
                        out.push(name.to_owned());
                    }
                    for (h, _) in heads {
                        out.push(self.child_or(name, h));
                    }
                    return;
                }
                if let Some(h) = read_ident(b, k) {
                    out.push(self.child_or(name, h));
                    return;
                }
            }
            out.push(name.to_owned());
        } else if self.roots.contains(name) {
            out.push(name.to_owned());
        } else if let Some(u) = self.reexports.get(name) {
            out.push(u.clone());
        }
    }

    /// Units named by the path starting at `j` (just after `crate::`).
    fn path_units(&self, b: &[u8], j: usize, out: &mut Vec<String>) {
        let j = skip_ws(b, j);
        if b.get(j) == Some(&b'{') {
            let inner = &b[j + 1..];
            for (name, end) in group_heads(inner) {
                self.units(inner, name, end, out);
            }
        } else if let Some(name) = read_ident(b, j) {
            self.units(b, name, j + name.len(), out);
        }
    }
}

/// Units this text refers to, with 1-based line numbers. `depth` is the
/// file's module depth below the crate root; `group` is set for a file
/// inside a group child, so `super::` to the group reaches its siblings.
fn root_refs(s: &str, depth: usize, group: Option<&str>, tree: &Tree) -> Vec<(String, usize)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut brace = 0i32;
    // Brace depths at which inline `mod x {` blocks opened.
    let mut inline: Vec<i32> = Vec::new();
    let mut line = 1;
    let ident_at = |i: usize| i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
    let mut found = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let ch = b[i];
        if ch == b'\n' {
            line += 1;
        } else if ch == b'{' {
            brace += 1;
        } else if ch == b'}' {
            brace -= 1;
            if inline.last() == Some(&brace) {
                inline.pop();
            }
        } else if b[i..].starts_with(b"mod ") && !ident_at(i) {
            let j = skip_ws(b, i + 4);
            if let Some(name) = read_ident(b, j) {
                let k = skip_ws(b, j + name.len());
                if b.get(k) == Some(&b'{') {
                    inline.push(brace);
                    brace += 1;
                    i = k + 1;
                    continue;
                }
            }
        } else if let Some(after) = crate_prefix(b, i) {
            // `crate::x`, `$crate::x`, `rustango::x` or `crate::{a, b::c}`.
            tree.path_units(b, after, &mut found);
            out.extend(found.drain(..).map(|n| (n, line)));
            i = after;
            continue;
        } else if b[i..].starts_with(b"super") && !ident_at(i) && !(i >= 2 && &b[i - 2..i] == b"::")
        {
            let mut k = i;
            let mut hops = 0;
            while b[k..].starts_with(b"super") {
                let after = skip_ws(b, k + 5);
                if !b[after..].starts_with(b"::") {
                    break;
                }
                hops += 1;
                k = skip_ws(b, after + 2);
            }
            let total = depth + inline.len();
            if hops > 0 && hops == total {
                tree.path_units(b, k, &mut found);
            } else if let (Some(g), true) = (group, hops > 0 && hops + 1 == total) {
                // A sibling inside the same group.
                if b.get(k) == Some(&b'{') {
                    for (name, _) in group_heads(&b[k + 1..]) {
                        found.push(tree.child_or(g, name));
                    }
                } else if let Some(name) = read_ident(b, k) {
                    found.push(tree.child_or(g, name));
                }
            }
            out.extend(found.drain(..).map(|n| (n, line)));
            i = k.max(i + 1);
            continue;
        }
        i += 1;
    }
    out
}

/// Byte offset after the `::` of a crate-root prefix starting at `i`.
fn crate_prefix(b: &[u8], i: usize) -> Option<usize> {
    let prev = if i > 0 { Some(b[i - 1]) } else { None };
    let boundary = !matches!(prev, Some(c) if c.is_ascii_alphanumeric() || c == b'_');
    for (word, ok) in [
        (&b"$crate"[..], true),
        (&b"crate"[..], boundary && prev != Some(b'$')),
        (&b"rustango"[..], boundary),
    ] {
        if ok && b[i..].starts_with(word) {
            let k = skip_ws(b, i + word.len());
            if b[k..].starts_with(b"::") {
                return Some(k + 2);
            }
        }
    }
    None
}

/// First segment of every path in a `{a, b::c, d::{e}}` group, with the
/// offset just past it.
fn group_heads(b: &[u8]) -> Vec<(&str, usize)> {
    let mut out = Vec::new();
    let mut depth = 1;
    let mut at_start = true;
    let mut i = 0;
    while i < b.len() && depth > 0 {
        match b[i] {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b',' if depth == 1 => at_start = true,
            c if depth == 1 && at_start && (c.is_ascii_alphanumeric() || c == b'_') => {
                let name = read_ident(b, i).expect("ident");
                out.push((name, i + name.len()));
                at_start = false;
                i += name.len();
                continue;
            }
            c if !c.is_ascii_whitespace() && depth == 1 => at_start = false,
            _ => {}
        }
        i += 1;
    }
    out
}

/// Top-level `mod x;` names and `pub use` bodies of one module file.
fn decls(text: &str) -> (BTreeSet<String>, Vec<String>) {
    let (text, _) = drop_test_items(&strip(text));
    let b = text.as_bytes();
    let mut mods = BTreeSet::new();
    let mut uses = Vec::new();
    let mut depth = 0;
    for (i, ch) in text.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ if depth == 0 && (i == 0 || b[i - 1] == b'\n' || b[i - 1] == b' ') => {
                let rest = &text[i..];
                let item = rest
                    .strip_prefix("pub(crate) ")
                    .or_else(|| rest.strip_prefix("pub "))
                    .unwrap_or(rest);
                if let Some(r) = item.strip_prefix("mod ") {
                    if let Some(name) = read_ident(r.as_bytes(), 0) {
                        if r[name.len()..].trim_start().starts_with(';') {
                            mods.insert(name.to_owned());
                        }
                    }
                } else if let Some(r) = item.strip_prefix("use ") {
                    if rest.starts_with("pub") {
                        uses.push(r[..r.find(';').unwrap_or(r.len())].to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    (mods, uses)
}

/// Root modules, group children and root re-exports
/// (`crate::Auto` is `sql`).
fn tree(src: &Path) -> Tree {
    let lib = std::fs::read_to_string(src.join("lib.rs")).expect("lib.rs");
    let (roots, uses) = decls(&lib);
    let mut tree = Tree {
        roots,
        ..Tree::default()
    };
    for g in GROUPS {
        let text = std::fs::read_to_string(src.join(g).join("mod.rs"))
            .unwrap_or_else(|_| panic!("group {g} has no src/{g}/mod.rs"));
        for m in decls(&text).0 {
            tree.children.insert(format!("{g}::{m}"));
        }
    }
    for c in MOVED_CHILDREN {
        tree.children.insert((*c).to_owned());
    }
    for u in uses {
        let u = u.strip_prefix("crate::").unwrap_or(&u);
        let Some((module, rest)) = u.split_once("::") else {
            continue;
        };
        if !tree.roots.contains(module) {
            continue;
        }
        let unit = match rest.split_once("::") {
            Some((child, _)) if tree.is_group(module) => tree.child_or(module, child),
            _ => module.to_owned(),
        };
        let tail = rest.rsplit("::").next().unwrap_or(rest);
        for name in tail.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if !name.is_empty() {
                tree.reexports.insert(name.to_owned(), unit.clone());
            }
        }
    }
    tree
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd {
        let p = e.expect("dir entry").path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Every unit, and production edges `(from, to) -> sites` between units.
fn edges(src: &Path) -> (BTreeSet<String>, BTreeMap<(String, String), Vec<String>>) {
    let tree = tree(src);
    let mut files = Vec::new();
    rs_files(src, &mut files);
    files.sort();
    let mut skipped: BTreeSet<PathBuf> = BTreeSet::new();
    let mut scanned = Vec::new();
    for f in files {
        let rel = f.strip_prefix(src).expect("under src").to_path_buf();
        let parts: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let root = parts[0].trim_end_matches(".rs");
        if !tree.roots.contains(root) {
            continue;
        }
        let name = parts.last().expect("a file name").clone();
        if name.ends_with("_tests.rs") {
            continue;
        }
        let unit = if tree.is_group(root) && parts.len() > 1 && parts[1] != "mod.rs" {
            tree.child_or(root, parts[1].trim_end_matches(".rs"))
        } else {
            root.to_owned()
        };
        let group = unit.contains("::").then_some(root);
        let depth = if name == "mod.rs" {
            parts.len() - 1
        } else {
            parts.len()
        };
        let text = std::fs::read_to_string(&f).expect("read source");
        let (text, test_mods) = drop_test_items(&strip(&text));
        let child_dir = if name == "mod.rs" {
            f.parent().expect("parent").to_path_buf()
        } else {
            f.with_extension("")
        };
        for m in test_mods {
            skipped.insert(child_dir.join(format!("{m}.rs")));
            // A directory module: its `mod.rs` and every file below it.
            skipped.insert(child_dir.join(&m));
        }
        let refs = root_refs(&text, depth, group, &tree);
        scanned.push((f, unit, rel.display().to_string(), refs));
    }
    let mut out: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for (f, unit, rel, refs) in scanned {
        if is_skipped(&skipped, &f) {
            continue;
        }
        for (to, line) in refs {
            if to != unit {
                out.entry((unit.clone(), to))
                    .or_default()
                    .push(format!("{rel}:{line}"));
            }
        }
    }
    let units = tree.roots.union(&tree.children).cloned().collect();
    (units, out)
}

/// `from -> to: reason` lines; `#` starts a comment line.
fn allowlist(text: &str) -> Result<BTreeMap<(String, String), String>, String> {
    let mut out = BTreeMap::new();
    for (n, raw) in text.lines().enumerate() {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        // `": "`, so `group::name` on the left is not split.
        let (edge, reason) = l
            .split_once(": ")
            .ok_or(format!("line {}: no `: reason`", n + 1))?;
        let (from, to) = edge
            .split_once("->")
            .ok_or(format!("line {}: no `->`", n + 1))?;
        if reason.trim().is_empty() {
            return Err(format!("line {}: empty reason", n + 1));
        }
        let key = (from.trim().to_owned(), to.trim().to_owned());
        if out.insert(key, reason.trim().to_owned()).is_some() {
            return Err(format!("line {}: duplicate entry", n + 1));
        }
    }
    Ok(out)
}

#[test]
fn every_module_respects_layers() {
    let dir = crate_dir();
    let (units, edges) = edges(&dir.join("src"));
    let layers: BTreeMap<&str, Layer> = LAYERS.iter().copied().collect();
    assert_eq!(
        layers.len(),
        LAYERS.len(),
        "a module is listed twice in LAYERS"
    );

    let unassigned: Vec<&String> = units
        .iter()
        .filter(|r| !layers.contains_key(r.as_str()))
        .collect();
    let stale_layers: Vec<&&str> = layers.keys().filter(|m| !units.contains(**m)).collect();
    assert!(
        unassigned.is_empty() && stale_layers.is_empty(),
        "LAYERS is out of date. Modules with no layer: {unassigned:?}. \
         Entries for modules that no longer exist: {stale_layers:?}."
    );

    let allowed = allowlist(&std::fs::read_to_string(dir.join(ALLOWLIST)).expect("allowlist"))
        .unwrap_or_else(|e| panic!("{ALLOWLIST}: {e}"));

    let mut upward: BTreeMap<(Layer, Layer), usize> = BTreeMap::new();
    let mut missing = Vec::new();
    let mut seen = BTreeSet::new();
    for ((from, to), sites) in &edges {
        let (lf, lt) = (layers[from.as_str()], layers[to.as_str()]);
        if lt <= lf {
            continue;
        }
        *upward.entry((lf, lt)).or_default() += 1;
        let key = (from.clone(), to.clone());
        if allowed.contains_key(&key) {
            seen.insert(key);
        } else {
            missing.push(format!(
                "{from} -> {to}: ?   ({lf:?} -> {lt:?}, {} refs, first {})",
                sites.len(),
                sites[0]
            ));
        }
    }
    let stale: Vec<String> = allowed
        .keys()
        .filter(|k| !seen.contains(*k))
        .map(|(f, t)| format!("{f} -> {t}"))
        .collect();

    let total: usize = upward.values().sum();
    eprintln!("upward edges (module pairs): {total}");
    for ((f, t), n) in &upward {
        eprintln!("  {f:?} -> {t:?}: {n}");
    }

    assert!(
        missing.is_empty(),
        "{} upward edge(s) not in {ALLOWLIST}:\n  {}\n\n\
         A module may use only its own layer or lower ones. Move the shared item down, \
         invert the dependency, or list the edge with a reason.",
        missing.len(),
        missing.join("\n  ")
    );
    assert!(
        stale.is_empty(),
        "{ALLOWLIST} lists edge(s) that are gone or no longer upward — delete them:\n  {}",
        stale.join("\n  ")
    );
}

#[cfg(test)]
mod parser_tests {
    use super::*;

    fn tree() -> Tree {
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        Tree {
            roots: set(&["sql", "core", "tenancy", "admin", GROUPS[0]]),
            children: [format!("{}::a", GROUPS[0]), format!("{}::b", GROUPS[0])]
                .into_iter()
                .collect(),
            reexports: BTreeMap::new(),
        }
    }

    fn refs_in(src: &str, depth: usize, group: Option<&str>) -> Vec<String> {
        let (text, _) = drop_test_items(&strip(src));
        let mut r: Vec<String> = root_refs(&text, depth, group, &tree())
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        r.sort();
        r.dedup();
        r
    }

    fn refs(src: &str, depth: usize) -> Vec<String> {
        refs_in(src, depth, None)
    }

    #[test]
    fn group_children_are_units() {
        let g = GROUPS[0];
        let (a, b) = (format!("{g}::a"), format!("{g}::b"));
        assert_eq!(
            refs(&format!("use crate::{g}::a::X;"), 1),
            std::slice::from_ref(&a)
        );
        assert_eq!(refs(&format!("use crate::{g}::Item;"), 1), [g.to_owned()]);
        assert_eq!(
            refs(&format!("use crate::{g}::{{a, b::Y, Item}};"), 1),
            [g.to_owned(), a.clone(), b.clone()]
        );
        assert_eq!(
            refs(&format!("use crate::{{sql, {g}::b}};"), 1),
            ["sql".to_owned(), b.clone()]
        );
        // From `src/<g>/b.rs`: `super::a` is a sibling, `super::super::sql` the root.
        assert_eq!(
            refs_in("use super::a::X; use super::super::sql::P;", 2, Some(g)),
            ["sql".to_owned(), a]
        );
    }

    #[test]
    fn plain_and_grouped_crate_paths() {
        assert_eq!(refs("use crate::sql::Pool;", 1), ["sql"]);
        assert_eq!(
            refs("use crate::{core, sql::{a, b}, tenancy::X};", 1),
            ["core", "sql", "tenancy"]
        );
        assert_eq!(refs("let x = $crate::admin::y;", 1), ["admin"]);
        assert_eq!(refs("let x = ::rustango::core::Model;", 1), ["core"]);
    }

    #[test]
    fn super_resolves_only_at_the_crate_root() {
        assert_eq!(refs("use super::sql::Pool;", 1), ["sql"]);
        assert!(
            refs("use super::sql::Pool;", 2).is_empty(),
            "a sibling, not the root"
        );
        assert_eq!(refs("use super::super::{core, x};", 2), ["core"]);
        assert_eq!(
            refs("mod inner { use super::super::tenancy::T; }", 1),
            ["tenancy"]
        );
    }

    #[test]
    fn files_below_a_test_only_module_dir_are_skipped() {
        let skipped: BTreeSet<PathBuf> = [PathBuf::from("src/templates/golden")].into();
        assert!(is_skipped(
            &skipped,
            std::path::Path::new("src/templates/golden/mod.rs")
        ));
        assert!(is_skipped(
            &skipped,
            std::path::Path::new("src/templates/golden/admin.rs")
        ));
        assert!(!is_skipped(
            &skipped,
            std::path::Path::new("src/templates/goldenrod.rs")
        ));
        assert!(!is_skipped(
            &skipped,
            std::path::Path::new("src/templates/mod.rs")
        ));
    }

    #[test]
    fn comments_strings_and_test_items_are_skipped() {
        let src = "// crate::admin\n/// [`x`](crate::tenancy::X)\nlet s = \"crate::core\";\n\
                   let r = r#\"crate::sql\"#;\n#[cfg(test)]\nmod tests { use crate::admin; }\n\
                   #[cfg(all(test, feature = \"x\"))]\nfn helper() { crate::tenancy::t(); }\n";
        assert!(refs(src, 1).is_empty());
        let (_, mods) = drop_test_items("#[cfg(test)]\n#[path = \"x.rs\"]\nmod run_tests;\n");
        assert_eq!(mods, ["run_tests"]);
    }

    #[test]
    fn cfg_any_test_is_production() {
        assert_eq!(
            refs(
                "#[cfg(any(test, feature = \"testkit\"))]\nuse crate::admin;",
                1
            ),
            ["admin"]
        );
    }

    #[test]
    fn lifetimes_do_not_open_char_literals() {
        assert_eq!(
            refs("fn f<'a>(x: &'a str) -> &'a crate::sql::T { todo!() }", 1),
            ["sql"]
        );
        assert_eq!(refs("let c = '{'; use crate::core::X;", 1), ["core"]);
    }

    #[test]
    fn allowlist_needs_a_reason() {
        assert!(allowlist("sql -> tenancy: impls for a tenant connection\n").is_ok());
        assert!(allowlist("http::urls -> tenancy: a\n").is_ok());
        assert!(allowlist("sql -> tenancy:\n").is_err());
        assert!(allowlist("sql -> tenancy: a\nsql -> tenancy: b\n").is_err());
    }
}
