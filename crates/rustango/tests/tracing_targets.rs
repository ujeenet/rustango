//! #1234 — every `tracing` event must live under the `rustango::` target
//! root, so that the conventional `RUST_LOG=rustango=warn` actually
//! reaches it.
//!
//! `target:` takes a **literal string**, not a path: `target: "crate::x"`
//! compiles happily and then sits in a namespace no realistic filter
//! matches. 48 call sites had drifted that way, several of them the only
//! diagnostic for a deliberately-swallowed failure. The mistake is
//! invisible in review — the string looks like a path — so it is worth a
//! machine check rather than vigilance.

use std::path::Path;

fn rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_tracing_event_uses_a_literal_crate_target() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    assert!(
        !files.is_empty(),
        "found no sources under {}",
        src.display()
    );

    let mut offenders = Vec::new();
    for file in &files {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        for (i, line) in text.lines().enumerate() {
            if line.contains(r#"target: "crate::"#) {
                offenders.push(format!("{}:{}", file.display(), i + 1));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "tracing targets must start with `rustango::`, not the literal \
         `crate::` — `RUST_LOG=rustango=…` cannot match these {} site(s):\n  {}",
        offenders.len(),
        offenders.join("\n  "),
    );
}

/// `text` with comments and string/char literals blanked (newlines kept),
/// so prose and generated-code templates cannot look like a call.
fn code_only(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for c in &mut out[from..to] {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    };
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"//") {
            let end = b[i..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(b.len(), |p| i + p);
            blank(&mut out, i, end);
            i = end;
        } else if b[i..].starts_with(b"/*") {
            let (mut depth, mut j) = (1, i + 2);
            while j < b.len() && depth > 0 {
                if b[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if b[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            blank(&mut out, i, j);
            i = j;
        } else if (b[i] == b'r' || b[i..].starts_with(b"br")) && (i == 0 || !ident(b[i - 1])) && {
            let s = if b[i] == b'b' { i + 2 } else { i + 1 };
            let h = b[s..].iter().take_while(|&&c| c == b'#').count();
            b.get(s + h) == Some(&b'"')
        } {
            let s = if b[i] == b'b' { i + 2 } else { i + 1 };
            let hashes = b[s..].iter().take_while(|&&c| c == b'#').count();
            let mut close = vec![b'"'];
            close.extend(std::iter::repeat_n(b'#', hashes));
            let body = s + hashes + 1;
            let end = b[body..]
                .windows(close.len())
                .position(|w| w == close.as_slice())
                .map_or(b.len(), |p| body + p + close.len());
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'"' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(b.len());
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'\'' {
            // A char literal (`'x'`, `'\n'`), not a lifetime.
            let len = if b.get(i + 1) == Some(&b'\\') {
                b[i + 2..].iter().position(|&c| c == b'\'').map(|p| p + 3)
            } else {
                let ch = text[i + 1..].chars().next().map_or(1, char::len_utf8);
                (b.get(i + 1 + ch) == Some(&b'\'')).then_some(ch + 2)
            };
            match len {
                Some(n) => {
                    blank(&mut out, i, i + n);
                    i += n;
                }
                None => i += 1,
            }
        } else {
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Event and span macros; the `_span` names first so `info` cannot
/// shadow `info_span`.
const TRACING_MACROS: &[&str] = &[
    "trace_span",
    "debug_span",
    "info_span",
    "warn_span",
    "error_span",
    "trace",
    "debug",
    "info",
    "warn",
    "error",
    "event",
    "span",
];

/// Macros a file names bare through `use tracing::{..}` / `use tracing::x;`.
fn bare_tracing_imports(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = code;
    while let Some(at) = rest.find("use tracing::") {
        let tail = &rest[at + "use tracing::".len()..];
        let end = tail.find(';').unwrap_or(tail.len());
        let list = tail[..end].trim_start_matches('{').trim_end_matches('}');
        out.extend(list.split(',').map(|s| s.trim().to_owned()));
        rest = &tail[end..];
    }
    out
}

/// Every tracing call in `code` that passes no `target:`, as line numbers.
fn implicit_target_calls(code: &str) -> Vec<usize> {
    let bare = bare_tracing_imports(code);
    let b = code.as_bytes();
    let mut lines = Vec::new();
    for name in TRACING_MACROS {
        let needle = format!("{name}!");
        let mut from = 0;
        while let Some(rel) = code[from..].find(&needle) {
            let at = from + rel;
            from = at + needle.len();
            let qualified = code[..at].ends_with("tracing::");
            let before = if qualified {
                at - "tracing::".len()
            } else {
                at
            };
            if before > 0
                && (b[before - 1].is_ascii_alphanumeric()
                    || b[before - 1] == b'_'
                    || b[before - 1] == b':')
            {
                continue;
            }
            if !qualified && !bare.iter().any(|n| n == name) {
                continue;
            }
            let args = code[from..].trim_start();
            let Some(args) = args.strip_prefix('(') else {
                continue;
            };
            if !args.trim_start().starts_with("target:") {
                lines.push(code[..at].matches('\n').count() + 1);
            }
        }
    }
    // `#[instrument]` takes its target as `target = "…"`.
    let mut from = 0;
    while let Some(rel) = code[from..].find("instrument") {
        let at = from + rel;
        from = at + "instrument".len();
        let head = code[..at].trim_end_matches("tracing::");
        if !head.trim_end().ends_with("#[") {
            continue;
        }
        let attr_end = code[from..].find(']').map_or(code.len(), |p| from + p);
        if !code[from..attr_end].contains("target") {
            lines.push(code[..at].matches('\n').count() + 1);
        }
    }
    lines.sort_unstable();
    lines
}

/// Default targets are `module_path!()`, so moving a module would
/// silently move its events out of `RUST_LOG=rustango::<old path>`.
/// Every call in `src/` (tests included) names its target instead.
#[test]
fn every_tracing_call_names_its_target() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    let mut offenders = Vec::new();
    for file in &files {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        for line in implicit_target_calls(&code_only(&text)) {
            offenders.push(format!("{}:{line}", file.display()));
        }
    }
    assert!(
        offenders.is_empty(),
        "pin `target: \"<module path>\"` on these {} tracing call(s):\n  {}",
        offenders.len(),
        offenders.join("\n  "),
    );
}

/// The scanner sees what it claims: calls in code, not in prose or strings.
#[test]
fn the_implicit_target_scanner_reads_code_only() {
    let src = r#####"
use tracing::{info, warn};
// tracing::info!("in a comment");
let s = "tracing::warn!(\"in a string\")";
let r = r#"info!("in a raw string")"#;
tracing::info!(target: "rustango::x", "pinned");
tracing::debug!(
    target: "rustango::x",
    "pinned over lines"
);
log::info!("another crate");
tracing::error!("implicit");
warn!(x = 1, "bare implicit");
#[tracing::instrument(skip_all)]
fn f() {}
#[instrument(target = "rustango::x")]
fn g() {}
"#####;
    assert_eq!(implicit_target_calls(&code_only(src)), vec![12, 13, 14]);
}
