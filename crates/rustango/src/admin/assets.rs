//! The admin's built-in static files: the stylesheet and its fonts.
//!
//! Served under `static_url` by the bare admin router and the tenant
//! admin alike, so pages never reach a CDN and `default-src 'self'`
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
        path: "admin.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!("static/admin.css"),
    },
    Asset {
        path: "fonts/InstrumentSans-latin.var.woff2",
        content_type: "font/woff2",
        bytes: include_bytes!("static/fonts/InstrumentSans-latin.var.woff2"),
    },
    Asset {
        path: "fonts/RedHatText-latin.var.woff2",
        content_type: "font/woff2",
        bytes: include_bytes!("static/fonts/RedHatText-latin.var.woff2"),
    },
    Asset {
        path: "fonts/SplineSansMono-latin.var.woff2",
        content_type: "font/woff2",
        bytes: include_bytes!("static/fonts/SplineSansMono-latin.var.woff2"),
    },
    Asset {
        path: "fonts/OFL.txt",
        content_type: "text/plain; charset=utf-8",
        bytes: include_bytes!("static/fonts/OFL.txt"),
    },
];

/// Every asset path, for routers that mount one route per file.
pub(crate) fn paths() -> impl Iterator<Item = &'static str> {
    ASSETS.iter().map(|a| a.path)
}

/// A short hash of every asset, for `?v=` on links: a new build gets new
/// URLs, so the immutable cache never serves a stale stylesheet. It names
/// no version, so the login page leaks none.
pub(crate) fn version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| {
        // FNV-1a: stable across builds and platforms, unlike `DefaultHasher`.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for a in ASSETS {
            for b in a.path.bytes().chain(a.bytes.iter().copied()) {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        format!("{:08x}", h >> 32)
    })
}

/// The response for `rel`, a path under `static_url` such as `admin.css`.
pub(crate) fn response(rel: &str) -> Option<Response> {
    let asset = ASSETS.iter().find(|a| a.path == rel)?;
    Some(
        (
            [
                (header::CONTENT_TYPE, HeaderValue::from_static(asset.content_type)),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=31536000, immutable"),
                ),
                (
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                ),
            ],
            asset.bytes,
        )
            .into_response(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_each_asset_and_nothing_else() {
        for p in paths() {
            let r = response(p).unwrap_or_else(|| panic!("{p}"));
            assert_eq!(r.status(), 200);
        }
        let css = response("admin.css").unwrap();
        assert_eq!(css.headers()[header::CONTENT_TYPE], "text/css; charset=utf-8");
        assert!(response("../Cargo.toml").is_none());
        assert!(response("fonts/").is_none());
        assert_eq!(version().len(), 8);
    }
}
