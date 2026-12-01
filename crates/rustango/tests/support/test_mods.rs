//! Test-only code blanked out of a source text, for the guards that scan
//! `src/`: a `#[cfg(test)]` (or `#[cfg(all(test, ..))]`) module serves nothing.

/// The index just past the `}` matching the `{` at `open`.
pub fn block_end(code: &str, open: usize) -> usize {
    let mut depth = 0usize;
    for (i, c) in code[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return open + i + 1;
                }
            }
            _ => {}
        }
    }
    code.len()
}

/// A `cfg` predicate that holds only under test: names `test`, not as `not(test)`.
fn test_only(pred: &str) -> bool {
    let words: Vec<&str> = pred
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    words.contains(&"test") && !words.contains(&"not") && !words.contains(&"any")
}

/// `code` with every test-only `mod ... { }` blanked; lines are kept.
pub fn without_test_mods(mut code: String) -> String {
    let mut from = 0;
    while let Some(p) = code[from..].find("#[cfg(").map(|p| p + from) {
        from = p + 1;
        let Some(close) = code[p..].find(")]").map(|c| c + p) else {
            break;
        };
        if !test_only(&code[p + "#[cfg(".len()..close]) {
            continue;
        }
        let rest = code[close + 2..].trim_start();
        let is_mod = rest.starts_with("mod ") || rest.starts_with("pub mod ");
        let Some(open) = code[p..].find('{').map(|o| o + p) else {
            continue;
        };
        if !is_mod || code[close..open].contains(';') {
            continue;
        }
        let end = block_end(&code, open);
        let blank: String = code[p..end]
            .chars()
            .map(|c| if c == '\n' { '\n' } else { ' ' })
            .collect();
        code.replace_range(p..end, &blank);
    }
    code
}

#[test]
fn test_only_modules_are_blanked() {
    let src = "fn a() {}\n#[cfg(all(\n    test,\n    feature = \"x\"\n))]\nmod t {\n  X;\n}\n\
               #[cfg(not(test))]\nmod live {\n  Y;\n}\n#[cfg(test)]\nmod u { Z; }\nfn b() {}";
    let out = without_test_mods(src.to_owned());
    assert!(!out.contains('X') && !out.contains('Z'), "{out}");
    assert!(out.contains('Y') && out.contains("fn b()"), "{out}");
    assert_eq!(out.lines().count(), src.lines().count());
}
