//! The words over an app's models in the sidebar and on the home page.

/// Show `heading` over the models of the app `app`, not the app's own label,
/// which migrations keep and people need not read.
///
/// ```ignore
/// rustango::inventory::submit! { rustango::admin::AdminAppHeading::new("sched", "Schedules") }
/// ```
#[non_exhaustive]
pub struct AdminAppHeading {
    pub app: &'static str,
    pub heading: &'static str,
}

impl AdminAppHeading {
    /// One registration, for `inventory::submit!`.
    #[must_use]
    pub const fn new(app: &'static str, heading: &'static str) -> Self {
        Self { app, heading }
    }
}

inventory::collect!(AdminAppHeading);

/// What the admin writes over the app `label`.
pub(crate) fn heading_of(label: &str) -> &str {
    let mut all = inventory::iter::<AdminAppHeading>.into_iter();
    all.find(|h| h.app == label).map_or(label, |h| h.heading)
}
