//! The one theme shared by every built-in page: the admin, tenant sign-in,
//! operator console, error pages and the dev pages.
//!
//! `tokens.css` holds every design value and `theme.css` every rule. Pages
//! link the served stylesheet (`<static_url>/theme.css?v=…`) or, when they
//! must stand alone, inline the same files. The project's override CSS
//! (`[theme] css`, `admin::Builder::theme_css`) loads after both, and a brand
//! colour sets only `--rg-brand` / `--rg-on-brand`.

#[cfg(feature = "admin")]
pub(crate) mod assets;

use std::sync::{Arc, RwLock};

/// The served stylesheet: tokens, the self-hosted fonts, then the theme.
#[cfg(feature = "admin")]
pub(crate) const THEME_CSS: &str = concat!(
    include_str!("tokens.css"),
    include_str!("fonts.css"),
    include_str!("theme.css")
);

/// Tokens and theme for a page that inlines them; it cannot reach the fonts.
const INLINE_CSS: &str = concat!(include_str!("tokens.css"), include_str!("theme.css"));

/// The `_theme_head.html` partial every built-in template set registers.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) const THEME_HEAD: (&str, &str) = ("_theme_head.html", include_str!("theme_head.html"));

/// The old style partials, empty now, so a project template that includes
/// one still renders. `_admin_styles.html` and `_op_styles.html` stay
/// included after the theme head as hooks.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) const THEME_TOKENS: (&str, &str) = (
    "_theme_tokens.html",
    "{# Empty: the theme loads through _theme_head.html. #}",
);

/// FNV-1a over `parts`: stable across builds, unlike `DefaultHasher`.
pub(crate) fn short_hash<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for b in part {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{:08x}", h >> 32)
}

/// Where the override stylesheet is served, under `static_url`.
#[cfg(feature = "admin")]
pub(crate) const OVERRIDE_PATH: &str = "theme-override.css";

/// The project's override stylesheet and its cache-busting hash.
pub(crate) struct ThemeOverride {
    pub(crate) css: Arc<str>,
    #[cfg_attr(not(feature = "admin"), allow(dead_code))] // read by the linked pages
    pub(crate) version: String,
}

/// Process-wide: the theme is project config, the same for every tenant.
static OVERRIDE: RwLock<Option<Arc<ThemeOverride>>> = RwLock::new(None);

/// Why an override stylesheet was refused.
#[derive(Debug)]
#[non_exhaustive]
pub struct BadThemeCss;

impl std::fmt::Display for BadThemeCss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // It is inlined into `<style>` on the standalone pages.
        f.write_str("theme CSS must not contain `</style`")
    }
}

impl std::error::Error for BadThemeCss {}

/// Install `css` as the project's theme: every built-in page (admin, tenant
/// sign-in, operator console, error pages) loads it after the built-in
/// theme, so it can override any `--rg-*` token or rule. Process-wide; the
/// last call wins, and an empty string removes it. `[theme] css` calls this
/// at boot.
///
/// # Errors
/// [`BadThemeCss`] when `css` contains `</style` (standalone pages inline it).
pub fn set_override_css(css: &str) -> Result<(), BadThemeCss> {
    if css.to_ascii_lowercase().contains("</style") {
        return Err(BadThemeCss);
    }
    let next = (!css.trim().is_empty()).then(|| {
        Arc::new(ThemeOverride {
            version: short_hash([css.as_bytes()]),
            css: Arc::from(css),
        })
    });
    *OVERRIDE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
    Ok(())
}

/// The installed override, if any.
pub(crate) fn override_css() -> Option<Arc<ThemeOverride>> {
    OVERRIDE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Read `[theme] css` (a path) and install it. Unset leaves the override alone.
///
/// # Errors
/// The file cannot be read, or holds `</style`.
#[cfg(all(feature = "config", feature = "manage"))]
pub(crate) fn apply_settings(
    settings: &crate::config::Settings,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let Some(path) = settings.theme.css.as_deref() else {
        return Ok(());
    };
    let css = std::fs::read_to_string(path)
        .map_err(|e| format!("[theme] css = {}: {e}", path.display()))?;
    set_override_css(&css).map_err(|e| format!("[theme] css = {}: {e}", path.display()))?;
    Ok(())
}

/// `_theme_head.html` variables for a page that links the files served under
/// `static_url`, the override after the theme.
#[cfg(feature = "admin")]
pub(crate) fn linked_vars(static_url: &str) -> Vec<(&'static str, String)> {
    let mut v = vec![(
        "theme_url",
        format!("{static_url}/theme.css?v={}", assets::version()),
    )];
    if let Some(o) = override_css() {
        v.push((
            "theme_override_url",
            format!("{static_url}/{OVERRIDE_PATH}?v={}", o.version),
        ));
    }
    v
}

/// `_theme_head.html` variables for a page that must stand alone (error pages).
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn inline_vars() -> Vec<(&'static str, String)> {
    vec![("theme_inline", inline_css())]
}

/// Merge theme variables into a JSON template context.
#[cfg(feature = "admin")]
pub(crate) fn insert_vars(ctx: &mut serde_json::Value, vars: Vec<(&'static str, String)>) {
    if let Some(map) = ctx.as_object_mut() {
        for (k, v) in vars {
            map.insert(k.to_owned(), serde_json::Value::String(v));
        }
    }
}

/// The theme and the override as one CSS string, for inlining.
pub(crate) fn inline_css() -> String {
    match override_css() {
        Some(o) => format!("{INLINE_CSS}\n{}", o.css),
        None => INLINE_CSS.to_owned(),
    }
}

/// `<style>` with the inlined theme, for a page built in Rust, carrying the
/// request's CSP nonce when there is one.
pub(crate) fn inline_style() -> String {
    #[cfg(any(feature = "admin", feature = "csp-nonce"))]
    let nonce = crate::middleware::csp_nonce::nonce_attr();
    #[cfg(not(any(feature = "admin", feature = "csp-nonce")))]
    let nonce = String::new();
    format!("<style{nonce}>\n{}</style>", inline_css())
}

/// A validated `#rrggbb` brand colour. Only this type reaches a page's
/// `<style>`, so operator input can never carry CSS of its own.
#[cfg(any(feature = "admin", all(feature = "config", feature = "template_views")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BrandColor([u8; 3]);

#[cfg(any(feature = "admin", all(feature = "config", feature = "template_views")))]
impl BrandColor {
    /// `#rgb` or `#rrggbb`, any case, surrounding space ignored.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        let rest = s.trim().strip_prefix('#')?;
        if !rest.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let digit = |i: usize| u8::from_str_radix(&rest[i..=i], 16).ok();
        let pair = |i: usize| u8::from_str_radix(&rest[i..i + 2], 16).ok();
        match rest.len() {
            3 => Some(Self([digit(0)? * 17, digit(1)? * 17, digit(2)? * 17])),
            6 => Some(Self([pair(0)?, pair(2)?, pair(4)?])),
            _ => None,
        }
    }

    /// Lowercase `#rrggbb`.
    pub(crate) fn hex(self) -> String {
        let [r, g, b] = self.0;
        format!("#{r:02x}{g:02x}{b:02x}")
    }

    /// WCAG relative luminance.
    fn luminance(self) -> f64 {
        let lin = |c: u8| {
            let c = f64::from(c) / 255.0;
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        let [r, g, b] = self.0;
        0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
    }

    /// `true` when white text on this colour meets WCAG AA (4.5:1).
    pub(crate) fn takes_white_text(self) -> bool {
        1.05 / (self.luminance() + 0.05) >= 4.5
    }

    /// The token overrides for `<style>:root{ … }`: the brand and, for a
    /// light brand, dark text on it. Every other accent shade derives in
    /// `tokens.css`.
    pub(crate) fn css_vars(self) -> String {
        let mut out = format!("--rg-brand: {};", self.hex());
        if !self.takes_white_text() {
            out.push_str(" --rg-on-brand: var(--rg-chrome);");
        }
        out
    }
}

/// [`BrandColor::css_vars`] for an optional, unvalidated setting.
#[cfg(any(feature = "admin", all(feature = "config", feature = "template_views")))]
pub(crate) fn brand_css(raw: Option<&str>) -> Option<String> {
    raw.and_then(BrandColor::parse).map(BrandColor::css_vars)
}

// The guards read the registered templates, so they need a template set.
#[cfg(all(test, any(feature = "admin", feature = "template_views")))]
mod tests {
    use super::*;

    /// Comments may name issues (`#253`) and are not shipped as colour.
    fn strip_comments(src: &str) -> String {
        let mut out = String::with_capacity(src.len());
        let mut rest = src;
        loop {
            let next = ["{#", "/*", "<!--", "//"]
                .iter()
                .filter_map(|open| rest.find(open).map(|i| (i, *open)))
                .min_by_key(|(i, _)| *i);
            let Some((i, open)) = next else {
                out.push_str(rest);
                return out;
            };
            // `//` opens a comment only at a line start or after a space (not in `https://`).
            if open == "//" && i > 0 && !rest[..i].ends_with([' ', '\n', '\t']) {
                out.push_str(&rest[..i + 2]);
                rest = &rest[i + 2..];
                continue;
            }
            out.push_str(&rest[..i]);
            let close = match open {
                "{#" => "#}",
                "/*" => "*/",
                "<!--" => "-->",
                _ => "\n",
            };
            rest = match rest[i + open.len()..].find(close) {
                Some(j) => &rest[i + open.len() + j + close.len()..],
                None => "",
            };
        }
    }

    /// The first colour literal in `src`: a hex colour or a colour function.
    fn colour_literal(src: &str) -> Option<String> {
        let text = strip_comments(src);
        let b = text.as_bytes();
        for (i, _) in text.match_indices('#') {
            let before_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'&');
            let hex = b[i + 1..]
                .iter()
                .take_while(|c| c.is_ascii_hexdigit())
                .count();
            let after_ok = b
                .get(i + 1 + hex)
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            if before_ok && after_ok && matches!(hex, 3 | 4 | 6 | 8) {
                return Some(text[i..=i + hex].to_owned());
            }
        }
        let lower = text.to_ascii_lowercase();
        [
            "rgb(", "rgba(", "hsl(", "hsla(", "hwb(", "lab(", "lch(", "oklab(", "oklch(", "color(",
        ]
        .iter()
        .find_map(|f| {
            lower.match_indices(f).find_map(|(i, _)| {
                let prev = lower[..i].chars().next_back();
                // `color-mix(` / `light-dark(` hold tokens, not values.
                (!prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-'))
                    .then(|| lower[i..].chars().take(24).collect())
            })
        })
    }

    /// The console's filter inputs must not take the full-width form-control
    /// rule, or the audit filter stacks one field per line.
    #[cfg(feature = "admin")]
    #[test]
    fn console_filter_bar_inputs_stay_on_one_line() {
        let theme = THEME_CSS;
        let rule = theme
            .lines()
            .find(|l| l.starts_with(".rg-console .filter-bar input"))
            .expect("a rule for the filter bar's inputs");
        assert!(rule.contains("width: auto"), "{rule}");
    }

    #[test]
    fn the_scanner_finds_literals_and_skips_comments() {
        assert_eq!(colour_literal("a{color:#fff}").as_deref(), Some("#fff"));
        assert!(colour_literal("b{background:rgba(0,0,0,.1)}").is_some());
        assert!(colour_literal("{# see #253 #}/* #1703 */ <a href=\"#i-x\">&#160;</a>").is_none());
        assert!(
            colour_literal("x{color:color-mix(in srgb, var(--rg-bg) 9%, transparent)}").is_none()
        );
    }

    /// Every registered built-in template, by name.
    fn registered_templates() -> Vec<(&'static str, &'static str)> {
        let mut sources: Vec<(&str, &str)> = vec![THEME_HEAD, THEME_TOKENS];
        #[cfg(feature = "admin")]
        sources.extend(crate::admin::templates::TEMPLATES.iter().copied());
        #[cfg(feature = "tenancy")]
        {
            sources.extend(crate::tenancy::admin::TENANT_TEMPLATES.iter().copied());
            sources.extend(
                crate::tenancy::operator_console::OPERATOR_TEMPLATES
                    .iter()
                    .copied(),
            );
        }
        #[cfg(feature = "template_views")]
        sources.extend(
            crate::http::error_pages::layer::BUILTIN_TEMPLATES
                .iter()
                .copied(),
        );
        sources
    }

    /// Every built-in page takes its colours from `tokens.css` alone, so a
    /// palette change or a brand colour reaches all of them.
    #[test]
    fn no_colour_literal_outside_the_token_file() {
        let mut sources = registered_templates();
        sources.push(("theme.css", include_str!("theme.css")));
        sources.push(("fonts.css", include_str!("fonts.css")));
        for (name, src) in sources {
            assert_eq!(
                colour_literal(src),
                None,
                "{name} holds a colour literal; add a token to styles/tokens.css and use var(--rg-…)"
            );
        }
    }

    /// The first `<style` block or `style=` attribute in `src`, outside comments.
    fn inline_style(src: &str) -> Option<String> {
        let text = strip_comments(src);
        let lower = text.to_ascii_lowercase();
        ["<style", " style=", "\tstyle=", "\nstyle="]
            .iter()
            .find_map(|needle| {
                lower
                    .find(needle)
                    .map(|i| text[i..].chars().take(60).collect())
            })
    }

    /// Rules live in `theme.css` only, so the project's override restyles
    /// every page. The one exception is `_theme_head.html`, which inlines
    /// the theme on standalone pages and sets the brand token.
    #[test]
    fn no_style_outside_the_theme() {
        for (name, src) in registered_templates() {
            if name == THEME_HEAD.0 {
                continue;
            }
            assert_eq!(
                inline_style(src),
                None,
                "{name}: move the rules into styles/theme.css"
            );
        }
    }

    /// HTML built in Rust takes its `<style>` from [`inline_style`] here.
    #[test]
    fn no_style_in_rust_built_html() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![root.clone()];
        let mut checked = 0;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                // The test helper looks for inline styles; it emits none.
                let allowed = ["styles/mod.rs", "testkit/support.rs"];
                if path.extension().is_none_or(|e| e != "rs")
                    || allowed.iter().any(|a| path.ends_with(a))
                {
                    continue;
                }
                let src = std::fs::read_to_string(&path).unwrap();
                // Tests may name the tags they look for.
                let code = src.split("#[cfg(test)]").next().unwrap_or_default();
                // Doc comments describe pages; only string literals ship.
                let code: String = code
                    .lines()
                    .filter(|l| l.trim_start().get(..2) != Some("//"))
                    .collect::<Vec<_>>()
                    .join("\n");
                checked += 1;
                let rel = path.strip_prefix(&root).unwrap().display().to_string();
                let lower = code.to_ascii_lowercase();
                for needle in ["<style", " style=\\\"", " style=\""] {
                    assert!(
                        !lower.contains(needle),
                        "{rel} builds HTML with `{needle}`; use crate::styles::inline_style() and theme.css classes"
                    );
                }
            }
        }
        assert!(checked > 100, "walked {checked} files");
    }

    #[cfg(any(feature = "admin", all(feature = "config", feature = "template_views")))]
    #[test]
    fn parses_short_and_long_hex() {
        assert_eq!(
            BrandColor::parse("#A1B").map(BrandColor::hex).as_deref(),
            Some("#aa11bb")
        );
        assert_eq!(
            BrandColor::parse(" #2C6FB0 ")
                .map(BrandColor::hex)
                .as_deref(),
            Some("#2c6fb0")
        );
        for bad in [
            "",
            "2c6fb0",
            "#1234",
            "#zzzzzz",
            "red",
            "</style>",
            "#2c6fb0;}",
        ] {
            assert_eq!(BrandColor::parse(bad), None, "{bad}");
        }
    }

    #[cfg(any(feature = "admin", all(feature = "config", feature = "template_views")))]
    #[test]
    fn a_light_brand_gets_dark_text() {
        let dark = brand_css(Some("#b84a24")).unwrap();
        assert_eq!(dark, "--rg-brand: #b84a24;");
        let light = brand_css(Some("#ffcc00")).unwrap();
        assert!(light.starts_with("--rg-brand: #ffcc00;"), "{light}");
        assert!(light.contains("--rg-on-brand:"), "{light}");
        assert_eq!(brand_css(Some("nope")), None);
    }
}
