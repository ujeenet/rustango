//! A custom admin view's page inside the admin frame, and what its user may do.
//!
//! A handler registered with [`crate::register_admin_view!`] reads an
//! [`AdminViewCtx`] from its request. Only the admin puts one there, after the
//! view's own gate let the user in, so no page renders around that gate.
//!
//! ```no_run
//! use axum::response::{IntoResponse, Response};
//! use axum::{
//!     body::Body,
//!     http::{Method, Request, StatusCode},
//! };
//! use rustango::admin::{AdminHtml, AdminPage, AdminViewCtx};
//! use rustango::sql::Pool;
//!
//! async fn stats(_pool: Pool, req: Request<Body>) -> Response {
//!     let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
//!         return StatusCode::FORBIDDEN.into_response(); // not an admin request
//!     };
//!     let mut body = AdminHtml::text("42 posts, 3 drafts");
//!     if ctx.holds("posts", "publish") {
//!         body = body
//!             .push(AdminHtml::trusted(r#"<form method="post" action=""#))
//!             .push(AdminHtml::text(&ctx.url("/posts/publish-all")))
//!             .push(AdminHtml::trusted(r#"">"#))
//!             .push(ctx.csrf_input())
//!             .push(AdminHtml::trusted(
//!                 "<button>Publish the drafts</button></form>",
//!             ));
//!     }
//!     ctx.render(AdminPage::new("Post statistics", body))
//! }
//!
//! rustango::register_admin_view!("posts", "stats", Method::GET, "Statistics", stats);
//! # fn main() {}
//! ```

use axum::http::header::RETRY_AFTER;
use axum::http::{Extensions, StatusCode};
use axum::response::{Html, IntoResponse as _, Response};
use serde_json::{json, Value};
use std::fmt;

use super::helpers::{chrome_context, current_csrf_input};
use super::templates::render_with_chrome;
use super::urls::AppState;
#[cfg(feature = "tenancy")]
use crate::core::tenant::RequestTenant;

/// HTML the admin writes into a page as it is.
///
/// There is no conversion from a plain string: [`text`](Self::text) escapes,
/// and [`trusted`](Self::trusted) is the one place a caller vouches for markup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdminHtml(String);

impl AdminHtml {
    /// Markup you vouch for: your own, or a template's that escapes its values.
    /// Never pass a user's input or a stored value; they run in the admin's origin.
    #[must_use]
    pub fn trusted(html: impl Into<String>) -> Self {
        Self(html.into())
    }

    /// Any text, escaped. Safe as element content and in a quoted attribute.
    #[must_use]
    pub fn text(text: &str) -> Self {
        Self(crate::text::html_escape(text))
    }

    /// This markup followed by `next`.
    #[must_use]
    pub fn push(mut self, next: Self) -> Self {
        self.0.push_str(&next.0);
        self
    }

    /// The markup.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One page for [`AdminViewCtx::render`]. Every text but the body is escaped.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AdminPage {
    /// The browser title and the heading in the top bar.
    pub title: String,
    /// A short line under the heading; empty for none.
    pub subtitle: String,
    /// The parent links before the heading, after the admin's home.
    pub crumbs: Vec<AdminCrumb>,
    /// The content.
    pub body: AdminHtml,
    /// The response status: 200 unless set, such as 422 for a form shown again.
    pub status: StatusCode,
}

with_setters!(AdminPage {
    with_subtitle => subtitle: String,
    with_crumbs => crumbs: Vec<AdminCrumb>,
    with_status => status: StatusCode,
});

impl AdminPage {
    /// A page with this heading and content.
    #[must_use]
    pub fn new(title: impl Into<String>, body: AdminHtml) -> Self {
        Self {
            title: title.into(),
            subtitle: String::new(),
            crumbs: Vec::new(),
            body,
            status: StatusCode::OK,
        }
    }
}

/// A link to a parent page.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AdminCrumb {
    /// The link's text.
    pub label: String,
    /// Where it goes, such as [`AdminViewCtx::url`].
    pub url: String,
}

impl AdminCrumb {
    /// A link to `url`.
    #[must_use]
    pub fn new(label: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            url: url.into(),
        }
    }
}

/// The admin request a custom view answers.
///
/// It has no constructor: a handler reads the one the admin put in its
/// request, so outside an admin view there is none and nothing is allowed.
#[derive(Clone)]
pub struct AdminViewCtx {
    state: AppState,
    table: &'static str,
    /// Whose admin answers; `None` for an app's own.
    #[cfg(feature = "tenancy")]
    tenant: Option<RequestTenant>,
}

impl fmt::Debug for AdminViewCtx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminViewCtx")
            .field("table", &self.table)
            .finish_non_exhaustive()
    }
}

#[cfg(all(feature = "tenancy", feature = "jobs-postgres"))]
impl crate::jobs::tenant::sealed::Sealed for AdminViewCtx {
    /// No slug when the tenant was not resolved.
    fn target(&self) -> (&crate::sql::Pool, Option<&crate::core::tenant::TenantSlug>) {
        let slug = match &self.tenant {
            Some(RequestTenant::Tenant(slug)) => Some(slug),
            _ => None,
        };
        (&self.state.pool, slug)
    }
}
#[cfg(all(feature = "tenancy", feature = "jobs-postgres"))]
impl crate::jobs::tenant::TenantBound for AdminViewCtx {}

impl AdminViewCtx {
    /// For the route of a view on `table`, once its gate passed.
    pub(crate) fn admitted(
        state: AppState,
        table: &'static str,
        #[cfg_attr(not(feature = "tenancy"), allow(unused_variables))] request: &Extensions,
    ) -> Self {
        Self {
            state,
            table,
            #[cfg(feature = "tenancy")]
            tenant: RequestTenant::get(request)
                .filter(|t| !matches!(t, RequestTenant::Global))
                .cloned(),
        }
    }

    #[cfg(feature = "_dynmodels")]
    pub(crate) fn state(&self) -> &AppState {
        &self.state
    }

    /// Whether this is a tenant's admin, whose rows are that tenant's. Pass
    /// the context to [`TenantJobs::on`](crate::jobs::TenantJobs::on) for its queue.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn is_tenant_admin(&self) -> bool {
        self.tenant.is_some()
    }

    /// Whether `table` is read-only in this admin for everyone, a superuser
    /// too: ask before a write that needs a codename of your own.
    #[must_use]
    pub fn read_only(&self, table: &str) -> bool {
        self.state.read_only(table)
    }

    /// Whether the user may read the audit log, its rows of this table at least.
    #[must_use]
    pub fn reads_audit(&self) -> bool {
        self.state.audit_reader().is_some() && self.holds(self.table, "view")
    }

    /// The request's context; `None` when no custom admin view is answering it.
    #[must_use]
    pub fn from_extensions(extensions: &Extensions) -> Option<Self> {
        extensions.get::<Self>().cloned()
    }

    /// Whether the user holds `{table}.{codename}`, by the check every admin
    /// page uses: a superuser holds all, a deny wins over a role's grant.
    ///
    /// `false` for a table this admin does not serve, and for `add`, `change`
    /// and `delete` on a read-only one, whoever asks.
    #[must_use]
    pub fn holds(&self, table: &str, codename: &str) -> bool {
        self.state.serves(table) && self.state.allows(table, codename)
    }

    /// `page` in the admin's frame: sidebar, brand, notice and scripts.
    #[must_use]
    pub fn render(&self, page: AdminPage) -> Response {
        render_in_frame(
            &self.state,
            self.table,
            "custom_page.html",
            page,
            Value::Null,
        )
    }

    /// The hidden CSRF field every form that posts to the admin needs.
    #[must_use]
    pub fn csrf_input(&self) -> AdminHtml {
        AdminHtml(current_csrf_input())
    }

    /// The nonce an inline `<script>` or `<style>` needs under a strict
    /// content security policy; empty when the app sets none.
    #[must_use]
    pub fn csp_nonce(&self) -> String {
        crate::middleware::csp_nonce::current().unwrap_or_default()
    }

    /// The Jobs page of the job `id` names, when this user may see it.
    #[cfg(feature = "jobs-postgres")]
    #[must_use]
    pub fn job_url(&self, id: &str) -> Option<String> {
        self.may_view_jobs()
            .then(|| super::jobs_page::job_path(&self.state.config.admin_prefix, id))
    }

    /// Whether this user may see the jobs, their runs and why one failed:
    /// the Jobs page's own `rustango_jobs.view`. Ask before a page of yours
    /// shows a job's error.
    #[cfg(feature = "jobs-postgres")]
    #[must_use]
    pub fn may_view_jobs(&self) -> bool {
        self.state.jobs_may(crate::jobs::admin_ops::JobsPerm::View)
    }

    /// `path` under this admin's mount, such as `/blog_post/stats`.
    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.state.config.admin_prefix)
    }
}

/// How long something took, for a page: `"0.4 ms"`, `"12 ms"`, `"1.25 s"`,
/// `"2 min 5 s"`, `"1 h 2 min"`.
///
/// ```
/// use std::time::Duration;
/// use rustango::admin::duration_words;
///
/// assert_eq!(duration_words(Duration::from_micros(40)), "under 0.1 ms");
/// assert_eq!(duration_words(Duration::from_micros(400)), "0.4 ms");
/// assert_eq!(duration_words(Duration::from_millis(12)), "12 ms");
/// assert_eq!(duration_words(Duration::from_millis(1250)), "1.25 s");
/// assert_eq!(duration_words(Duration::from_secs(125)), "2 min 5 s");
/// assert_eq!(duration_words(Duration::from_secs(3725)), "1 h 2 min");
/// ```
#[must_use]
pub fn duration_words(took: std::time::Duration) -> String {
    let secs = took.as_secs();
    // Rounded down, so the unit never changes under the number.
    if took.as_micros() < 100 {
        "under 0.1 ms".to_owned()
    } else if took.as_micros() < 1_000 {
        format!("0.{} ms", took.as_micros() / 100)
    } else if secs < 1 {
        format!("{} ms", took.as_millis())
    } else if secs < 60 {
        format!("{secs}.{:02} s", took.subsec_millis() / 10)
    } else if secs < 3_600 {
        format!("{} min {} s", secs / 60, secs % 60)
    } else {
        format!("{} h {} min", secs / 3_600, secs % 3_600 / 60)
    }
}

/// `page` in the admin's frame through `template`, which extends
/// `custom_page.html`; `vars` adds the template's own values. `active` marks
/// the sidebar entry.
pub(crate) fn render_in_frame(
    state: &AppState,
    active: &str,
    template: &str,
    page: AdminPage,
    vars: Value,
) -> Response {
    let crumbs: Vec<_> = page
        .crumbs
        .iter()
        .map(|c| json!({ "label": c.label, "url": c.url }))
        .collect();
    let mut ctx = json!({
        "page_title": page.title,
        "page_subtitle": page.subtitle,
        "page_crumbs": crumbs,
        "page_body": page.body.as_str(),
    });
    if let (Some(map), Value::Object(extra)) = (ctx.as_object_mut(), vars) {
        map.extend(extra);
    }
    let html = render_with_chrome(template, ctx, chrome_context(state, Some(active)));
    let mut res = (page.status, Html(html)).into_response();
    if page.status == StatusCode::SERVICE_UNAVAILABLE {
        res.headers_mut().insert(RETRY_AFTER, 1.into());
    }
    res
}

#[cfg(test)]
mod tests {
    use super::{AdminHtml, AdminViewCtx};

    #[test]
    fn text_is_escaped_and_trusted_is_not() {
        let html = AdminHtml::text("<b>\"&'").push(AdminHtml::trusted("<i>x</i>"));
        assert!(!html.as_str().contains("<b>"), "{}", html.as_str());
        assert!(!html.as_str().contains('"'), "{}", html.as_str());
        assert!(html.as_str().ends_with("<i>x</i>"));
    }

    #[test]
    fn a_request_outside_the_admin_has_no_context() {
        assert!(AdminViewCtx::from_extensions(&axum::http::Extensions::new()).is_none());
    }
}
