//! Design tokens shared by every built-in page: the admin, the tenant
//! login, the operator console and the error pages.
//!
//! `tokens.css` is the one file that holds colour values. Pages inline it
//! through the `_theme_tokens.html` partial (nonce'd, so a strict CSP runs
//! it), and a brand colour overrides only `--rg-brand` / `--rg-on-brand`.

/// The `_theme_tokens.html` partial: `tokens.css` in a nonce'd `<style>`.
/// `raw` keeps Tera from reading the CSS.
pub(crate) const THEME_TOKENS: (&str, &str) = (
    "_theme_tokens.html",
    concat!(
        "<style nonce=\"{{ csp_nonce }}\">{% raw %}\n",
        include_str!("tokens.css"),
        "{% endraw %}</style>\n"
    ),
);

/// A validated `#rrggbb` brand colour. Only this type reaches a page's
/// `<style>`, so operator input can never carry CSS of its own.
#[cfg(any(feature = "admin", feature = "config"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BrandColor([u8; 3]);

#[cfg(any(feature = "admin", feature = "config"))]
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
            3 => Some(Self([
                digit(0)? * 17,
                digit(1)? * 17,
                digit(2)? * 17,
            ])),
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
#[cfg(any(feature = "admin", feature = "config"))]
pub(crate) fn brand_css(raw: Option<&str>) -> Option<String> {
    raw.and_then(BrandColor::parse).map(BrandColor::css_vars)
}

#[cfg(test)]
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
            let hex = b[i + 1..].iter().take_while(|c| c.is_ascii_hexdigit()).count();
            let after_ok = b.get(i + 1 + hex).is_none_or(|c| !c.is_ascii_alphanumeric());
            if before_ok && after_ok && matches!(hex, 3 | 4 | 6 | 8) {
                return Some(text[i..=i + hex].to_owned());
            }
        }
        let lower = text.to_ascii_lowercase();
        ["rgb(", "rgba(", "hsl(", "hsla(", "hwb(", "lab(", "lch(", "oklab(", "oklch(", "color("]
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

    #[test]
    fn the_scanner_finds_literals_and_skips_comments() {
        assert_eq!(colour_literal("a{color:#fff}").as_deref(), Some("#fff"));
        assert!(colour_literal("b{background:rgba(0,0,0,.1)}").is_some());
        assert!(colour_literal("{# see #253 #}/* #1703 */ <a href=\"#i-x\">&#160;</a>").is_none());
        assert!(colour_literal("x{color:color-mix(in srgb, var(--rg-bg) 9%, transparent)}").is_none());
    }

    /// Every built-in page takes its colours from `tokens.css` alone, so a
    /// palette change or a brand colour reaches all of them.
    #[test]
    fn no_colour_literal_outside_the_token_file() {
        let mut sources: Vec<(&str, &str)> = Vec::new();
        #[cfg(feature = "admin")]
        {
            sources.extend(crate::admin::templates::TEMPLATES.iter().copied());
            sources.push(("admin.css", include_str!("../admin/static/admin.css")));
        }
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
        sources.extend(crate::http::error_pages::layer::BUILTIN_TEMPLATES.iter().copied());
        assert!(!sources.is_empty());
        for (name, src) in sources {
            if name == THEME_TOKENS.0 {
                continue;
            }
            assert_eq!(
                colour_literal(src),
                None,
                "{name} holds a colour literal; add a token to styles/tokens.css and use var(--rg-…)"
            );
        }
    }

    #[cfg(any(feature = "admin", feature = "config"))]
    #[test]
    fn parses_short_and_long_hex() {
        assert_eq!(BrandColor::parse("#A1B").map(BrandColor::hex).as_deref(), Some("#aa11bb"));
        assert_eq!(BrandColor::parse(" #2C6FB0 ").map(BrandColor::hex).as_deref(), Some("#2c6fb0"));
        for bad in ["", "2c6fb0", "#1234", "#zzzzzz", "red", "</style>", "#2c6fb0;}"] {
            assert_eq!(BrandColor::parse(bad), None, "{bad}");
        }
    }

    #[cfg(any(feature = "admin", feature = "config"))]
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
