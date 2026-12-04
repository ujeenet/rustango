//! Server-rendered HTML: template views, filters and extensions,
//! sitemaps, feeds and flat pages.

/// Generic class-based views for HTML templates —
/// `ListView`, `DetailView`, `CreateView`, `UpdateView`, `DeleteView` over
/// `#[derive(Model)]` schemas, rendered with Tera. The HTML sibling of
/// [`viewset`](crate::api::viewset). Runs on all three backends. See [`views`] for
/// usage and the Tera context shape.
#[cfg(feature = "template_views")]
pub mod views;

/// DEBUG template-error overlay — see [`debug`].
#[cfg(feature = "_tera")]
pub mod debug;

#[cfg(all(feature = "_tera", feature = "_axum"))]
pub mod context_processors;

/// Custom template filters and functions — see
/// [`extensions`].
#[cfg(feature = "_tera")]
pub mod extensions;

/// The Tera engine the framework renders with, so your code names the
/// same version (`rustango::templates::tera::Context`).
#[cfg(feature = "_tera")]
pub use tera;

/// Everyday template filters — `pluralize`,
/// `truncatewords`, `linebreaks`, `default_if_none`. See
/// [`default_filters`].
#[cfg(feature = "template_views")]
pub mod default_filters;

/// Human-readable template filters — `intcomma`, `intword`,
/// `naturalsize`, `ordinal`, `apnumber`, `naturaltime`, `naturalday`.
/// See [`humanize`].
#[cfg(feature = "template_views")]
pub mod humanize;

/// XML sitemap rendering. Write a `Sitemap`
/// impl (or pass a `Vec<SitemapEntry>`) and call
/// [`sitemaps::render_sitemap`]. For large sites,
/// [`sitemaps::render_sitemap_index`] points crawlers at child sitemaps.
pub mod sitemaps;

/// RSS 2.0 and Atom 1.0 feed rendering.
/// Build a [`syndication::Feed`] with channel metadata and
/// [`syndication::FeedItem`]s, then call [`syndication::render_rss`] or
/// [`syndication::render_atom`].
pub mod syndication;

/// Static "flat pages" — about, terms, privacy. Build a
/// [`flatpages::FlatPageMap`] (path → [`flatpages::FlatPage`]) and mount
/// [`flatpages::flatpages_middleware`]. A matching request serves the page
/// body as `text/html`, or a content-type you choose. Tera wrapping is up
/// to you.
#[cfg(feature = "_axum")]
pub mod flatpages;

#[cfg(all(test, feature = "_tera"))]
mod golden;
