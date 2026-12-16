//! The theme's static files: the stylesheet, its fonts and the project's
//! override.
//!
//! Served under `static_url` by the bare admin, the tenant admin and the
//! operator console, so pages never reach a CDN and `default-src 'self'`
//! covers them. Links carry `?v=<hash>`, so a long immutable cache is safe.

use std::sync::OnceLock;

use axum::http::{header, HeaderValue};
use axum::response::{IntoResponse, Response};

/// One embedded file, by its path under `static_url`.
struct Asset {
    path: &'static str,
    content_type: &'static str,
    bytes: &'static [u8],
}

const ASSETS: &[Asset] = &[
    Asset {
        path: "theme.css",
        content_type: "text/css; charset=utf-8",
        bytes: super::THEME_CSS.as_bytes(),
    },
    Asset {
        path: "fonts/InstrumentSans-latin.var.woff2",
        content_type: "font/woff2",
        bytes: include_bytes!("fonts/InstrumentSans-latin.var.woff2"),
    },
    Asset {
        path: "fonts/RedHatText-latin.var.woff2",
        content_type: "font/woff2",
        bytes: include_bytes!("fonts/RedHatText-latin.var.woff2"),
    },
    Asset {
        path: "fonts/SplineSansMono-latin.var.woff2",
        content_type: "font/woff2",
        bytes: include_bytes!("fonts/SplineSansMono-latin.var.woff2"),
    },
    Asset {
        path: "fonts/OFL.txt",
        content_type: "text/plain; charset=utf-8",
        bytes: include_bytes!("fonts/OFL.txt"),
    },
];

pub(crate) use super::OVERRIDE_PATH;

/// Every asset path, for routers that mount one route per file. The
/// override route answers 404 until one is installed.
pub(crate) fn paths() -> impl Iterator<Item = &'static str> {
    ASSETS.iter().map(|a| a.path).chain([OVERRIDE_PATH])
}

/// A short hash of every built-in asset, for `?v=` on links: a new build gets
/// new URLs, so the immutable cache never serves a stale stylesheet. It names
/// no version, so the login page leaks none.
pub(crate) fn version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| super::short_hash(ASSETS.iter().flat_map(|a| [a.path.as_bytes(), a.bytes])))
}

/// The response for `rel`, a path under `static_url` such as `theme.css`.
pub(crate) fn response(rel: &str) -> Option<Response> {
    if rel == OVERRIDE_PATH {
        let o = super::override_css()?;
        return Some(file_response(
            "text/css; charset=utf-8",
            o.css.as_bytes().to_vec(),
        ));
    }
    let asset = ASSETS.iter().find(|a| a.path == rel)?;
    Some(file_response(asset.content_type, asset.bytes))
}

fn file_response(content_type: &'static str, body: impl Into<axum::body::Body>) -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        body.into(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_each_asset_and_nothing_else() {
        for p in paths().filter(|p| *p != OVERRIDE_PATH) {
            let r = response(p).unwrap_or_else(|| panic!("{p}"));
            assert_eq!(r.status(), 200);
        }
        let css = response("theme.css").unwrap();
        assert_eq!(
            css.headers()[header::CONTENT_TYPE],
            "text/css; charset=utf-8"
        );
        assert!(response("../Cargo.toml").is_none());
        assert!(response("fonts/").is_none());
        assert_eq!(version().len(), 8);
    }
}
