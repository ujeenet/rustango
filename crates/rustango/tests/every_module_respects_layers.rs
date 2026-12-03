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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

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
    // text
    ("text", L0),
    ("numberformat", L0),
    ("timesince", L0),
    ("dateformat", L0),
    ("dateparse", L0),
    ("dates", L0),
    ("http_date", L0),
    ("base36", L0),
    ("base62", L0),
    ("lorem", L0),
    ("csv", L0),
    // crypto
    ("crypto", L0),
    ("signing", L0),
    ("signed_url", L0),
    ("secrets", L0),
    ("sealed", L0),
    ("random", L0),
    ("aead", L0),
    ("hex", L0),
    ("secret_keys", L0),
    // config, logging, private leaf helpers
    ("config", L0),
    ("env", L0),
    ("logging", L0),
    ("text_file", L0),
    ("private_file", L0),
    ("panic_guard", L0),
    ("cidr", L0),
    ("boot_slot", L0),
    // leaf seams the ORM and auth use; they stay put until P3
    ("url_codec", L0),
    ("clock", L0),
    // ORM heart
    ("core", L1),
    ("sql", L1),
    ("query", L1),
    ("migrate", L1),
    ("cli_args", L1),
    ("cli_verbs", L1),
    // orm::
    ("audit", L1),
    ("contenttypes", L1),
    ("soft_delete", L1),
    ("composite_pk", L1),
    ("inheritance", L1),
    ("manager", L1),
    ("casts", L1),
    ("prunable", L1),
    ("fixtures", L1),
    ("databases", L1),
    ("signals", L1),
    ("validators", L1),
    // macros emit `list_params`
    ("list_params", L1),
    // snapshots audit/signals task-locals for spawned work; not a leaf
    ("task_context", L1),
    // services
    ("cache", L2),
    ("cache_fragment", L2),
    ("feature_flags", L2),
    ("distributed_lock", L2),
    ("email", L2),
    ("email_jobs", L2),
    ("mailable", L2),
    ("notifications", L2),
    ("events", L2),
    ("jobs", L2),
    ("scheduler", L2),
    ("webhook_delivery", L2),
    ("storage", L2),
    ("uploads", L2),
    ("file_name", L2),
    ("media", L2),
    ("i18n", L2),
    // forms, api::
    ("forms", L3),
    ("serializer", L3),
    ("openapi", L3),
    ("jsonapi", L3),
    ("api_version", L3),
    ("pagination", L3),
    ("access", L3),
    ("viewset", L3),
    ("fk_target", L3),
    // auth::
    ("passwords", L3),
    ("password_hashers", L3),
    ("password_validators", L3),
    ("jwt", L3),
    ("jti_store", L3),
    ("totp", L3),
    ("passkey", L3),
    ("hmac_auth", L3),
    ("api_keys", L3),
    ("bearer", L3),
    ("auth_decorators", L3),
    ("auth_flows", L3),
    ("permissions", L3),
    ("object_permissions", L3),
    ("account_lockout", L3),
    ("login_field", L3),
    ("login_throttle", L3),
    ("oauth2", L3),
    ("session", L3),
    ("sessions", L3),
    // http::
    ("errors", L3),
    ("api_errors", L3),
    ("problem_details", L3),
    ("content_negotiation", L3),
    ("cookies", L3),
    ("http_methods", L3),
    ("http_query", L3),
    ("params", L3),
    ("shortcuts", L3),
    ("redirects", L3),
    ("urls", L3),
    ("csv_response", L3),
    ("messages", L3),
    ("sse", L3),
    ("ws", L3),
    ("webhook", L3),
    ("http_client", L3),
    ("outbound", L3),
    ("static_files", L3),
    ("health", L3),
    ("vary", L3),
    // middleware::
    ("cors", L3),
    ("rate_limit", L3),
    ("request_id", L3),
    ("ip_filter", L3),
    ("host_validation", L3),
    ("ssl_redirect", L3),
    ("body_limit", L3),
    ("request_timeout", L3),
    ("atomic_request", L3),
    ("real_ip", L3),
    ("maintenance", L3),
    ("trailing_slash", L3),
    ("method_override", L3),
    ("security_headers", L3),
    ("csp_nonce", L3),
    ("compression", L3),
    ("etag", L3),
    ("access_log", L3),
    ("tenant_log", L3),
    ("tracing_layer", L3),
    ("server_timing", L3),
    ("cache_page", L3),
    ("metrics", L3),
    // templates::
    ("template_views", L3),
    ("template_debug", L3),
    ("template_context_processors", L3),
    ("template_extensions", L3),
    ("default_filters", L3),
    ("humanize", L3),
    ("sitemaps", L3),
    ("syndication", L3),
    ("flatpages", L3),
    ("email_templates", L3),
    // app layer
    ("admin", L4),
    ("tenancy", L4),
    ("extractors", L4),
    ("sso", L4),
    ("mcp", L4),
    ("server", L4),
    ("shutdown", L4),
    ("welcome", L4),
    ("manage", L4),
    ("manage_interactive", L4),
    ("dbshell", L4),
    // `RustangoError` has a `From` impl for every framework error.
    ("error", L4),
    // middleware that reads admin or tenancy state
    ("debug_panel", L4),
    ("livereload", L4),
    ("idempotency", L4),
    ("rate_limit_cache", L4),
    // testkit::
    ("testkit", L4),
    ("test_client", L4),
    ("test_server", L4),
    ("test_assertions", L4),
    ("test_filter", L4),
    ("test_data", L4),
    ("test_factory", L4),
    ("test_settings", L4),
    ("test_db", L4),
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

/// Root module names this text refers to, with 1-based line numbers.
/// `depth` is the file's module depth below the crate root.
fn root_refs(
    s: &str,
    depth: usize,
    roots: &BTreeSet<String>,
    reexports: &BTreeMap<String, String>,
) -> Vec<(String, usize)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut brace = 0i32;
    // Brace depths at which inline `mod x {` blocks opened.
    let mut inline: Vec<i32> = Vec::new();
    let mut line = 1;
    let push = |name: &str, line: usize, out: &mut Vec<(String, usize)>| {
        if roots.contains(name) {
            out.push((name.to_owned(), line));
        } else if let Some(m) = reexports.get(name) {
            out.push((m.clone(), line));
        }
    };
    let ident_at = |i: usize| i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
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
            let j = skip_ws(b, after);
            if b.get(j) == Some(&b'{') {
                for name in group_heads(&b[j + 1..]) {
                    push(name, line, &mut out);
                }
            } else if let Some(name) = read_ident(b, j) {
                push(name, line, &mut out);
            }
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
            if hops > 0 && hops == depth + inline.len() {
                if b.get(k) == Some(&b'{') {
                    for name in group_heads(&b[k + 1..]) {
                        push(name, line, &mut out);
                    }
                } else if let Some(name) = read_ident(b, k) {
                    push(name, line, &mut out);
                }
            }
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

/// First segment of every path in a `{a, b::c, d::{e}}` group.
fn group_heads(b: &[u8]) -> Vec<&str> {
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
                out.push(name);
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

/// Root modules declared in `lib.rs`, and root re-exports mapped to the
/// module they come from (`crate::Auto` is `sql`).
fn roots_of(lib: &str) -> (BTreeSet<String>, BTreeMap<String, String>) {
    let lib = strip(lib);
    let b = lib.as_bytes();
    let mut roots = BTreeSet::new();
    let mut uses = Vec::new();
    let mut depth = 0;
    for (i, ch) in lib.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ if depth == 0 && (i == 0 || b[i - 1] == b'\n' || b[i - 1] == b' ') => {
                let rest = &lib[i..];
                let item = rest
                    .strip_prefix("pub(crate) ")
                    .or_else(|| rest.strip_prefix("pub "))
                    .unwrap_or(rest);
                if let Some(r) = item.strip_prefix("mod ") {
                    if let Some(name) = read_ident(r.as_bytes(), 0) {
                        if r[name.len()..].trim_start().starts_with(';') {
                            roots.insert(name.to_owned());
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
    let mut reexports = BTreeMap::new();
    for u in uses {
        let u = u.strip_prefix("crate::").unwrap_or(&u);
        let Some((module, rest)) = u.split_once("::") else {
            continue;
        };
        if !roots.contains(module) {
            continue;
        }
        let tail = rest.rsplit("::").next().unwrap_or(rest);
        for name in tail.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if !name.is_empty() {
                reexports.insert(name.to_owned(), module.to_owned());
            }
        }
    }
    (roots, reexports)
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

/// Production edges `(from, to) -> sites` between root modules.
fn edges(src: &Path) -> (BTreeSet<String>, BTreeMap<(String, String), Vec<String>>) {
    let lib = std::fs::read_to_string(src.join("lib.rs")).expect("lib.rs");
    let (roots, reexports) = roots_of(&lib);
    let mut out: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for module in &roots {
        let mut files = Vec::new();
        let single = src.join(format!("{module}.rs"));
        if single.exists() {
            files.push(single);
        }
        rs_files(&src.join(module), &mut files);
        let mut skipped: BTreeSet<PathBuf> = BTreeSet::new();
        let mut scanned = Vec::new();
        for f in files {
            let name = f
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            if name.ends_with("_tests.rs") {
                continue;
            }
            let rel = f.strip_prefix(src).expect("under src").to_path_buf();
            let parts = rel.components().count();
            let depth = if name == "mod.rs" { parts - 1 } else { parts };
            let text = std::fs::read_to_string(&f).expect("read source");
            let (text, test_mods) = drop_test_items(&strip(&text));
            let child_dir = if name == "mod.rs" {
                f.parent().expect("parent").to_path_buf()
            } else {
                f.with_extension("")
            };
            for m in test_mods {
                skipped.insert(child_dir.join(format!("{m}.rs")));
                skipped.insert(child_dir.join(&m).join("mod.rs"));
            }
            scanned.push((
                f,
                rel.display().to_string(),
                root_refs(&text, depth, &roots, &reexports),
            ));
        }
        for (f, rel, refs) in scanned {
            if skipped.contains(&f) {
                continue;
            }
            for (to, line) in refs {
                if &to != module {
                    out.entry((module.clone(), to))
                        .or_default()
                        .push(format!("{rel}:{line}"));
                }
            }
        }
    }
    (roots, out)
}

/// `from -> to: reason` lines; `#` starts a comment line.
fn allowlist(text: &str) -> Result<BTreeMap<(String, String), String>, String> {
    let mut out = BTreeMap::new();
    for (n, raw) in text.lines().enumerate() {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (edge, reason) = l
            .split_once(':')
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
    let (roots, edges) = edges(&dir.join("src"));
    let layers: BTreeMap<&str, Layer> = LAYERS.iter().copied().collect();
    assert_eq!(
        layers.len(),
        LAYERS.len(),
        "a module is listed twice in LAYERS"
    );

    let unassigned: Vec<&String> = roots
        .iter()
        .filter(|r| !layers.contains_key(r.as_str()))
        .collect();
    let stale_layers: Vec<&&str> = layers.keys().filter(|m| !roots.contains(**m)).collect();
    assert!(
        unassigned.is_empty() && stale_layers.is_empty(),
        "LAYERS is out of date. Root modules with no layer: {unassigned:?}. \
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

    fn roots() -> BTreeSet<String> {
        ["sql", "core", "tenancy", "admin"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    fn refs(src: &str, depth: usize) -> Vec<String> {
        let (text, _) = drop_test_items(&strip(src));
        let mut r: Vec<String> = root_refs(&text, depth, &roots(), &BTreeMap::new())
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        r.sort();
        r.dedup();
        r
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
        assert!(allowlist("sql -> tenancy: impls for DatabaseConn\n").is_ok());
        assert!(allowlist("sql -> tenancy:\n").is_err());
        assert!(allowlist("sql -> tenancy: a\nsql -> tenancy: b\n").is_err());
    }
}
