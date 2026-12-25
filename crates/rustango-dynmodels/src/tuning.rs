//! What a [`DynView::customize`] hook may set on the view's `ViewSet`.

use std::sync::Arc;

use super::{DynModel, DynModelError};
use rustango::__dynmodels as seam;
use rustango::api::viewset::{ViewSet, ViewSetFilter, ViewSetThrottle, WriteAction};

#[cfg(doc)]
use super::DynView;

pub(crate) type Step = Arc<dyn Fn(ViewSet) -> ViewSet + Send + Sync>;

/// The settings a [`DynView::customize`] hook changes: pages, order,
/// throttles, write routes and row filters. It never hands out the `ViewSet`,
/// so no hook can drop the view's codenames or serve another pool.
///
/// A wrong field name does not stop the chain: `customize` returns the first.
pub struct DynTuning {
    model: DynModel,
    fields: Vec<String>,
    steps: Vec<Step>,
    pub(crate) filters_rows: bool,
    error: Option<DynModelError>,
}

impl std::fmt::Debug for DynTuning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynTuning")
            .field("table", &self.model.table())
            .finish_non_exhaustive()
    }
}

impl DynTuning {
    pub(crate) fn new(model: &DynModel, fields: &[String]) -> Self {
        Self {
            model: model.clone(),
            fields: fields.to_vec(),
            steps: Vec::new(),
            filters_rows: false,
            error: None,
        }
    }

    pub(crate) fn finish(self) -> Result<Vec<Step>, DynModelError> {
        match self.error {
            Some(e) => Err(e),
            None => Ok(self.steps),
        }
    }

    fn step(&mut self, f: impl Fn(ViewSet) -> ViewSet + Send + Sync + 'static) -> &mut Self {
        self.steps.push(Arc::new(f));
        self
    }

    /// `f`, or keep why not.
    fn checked(
        &mut self,
        ok: Result<(), DynModelError>,
        f: impl Fn(ViewSet) -> ViewSet + Send + Sync + 'static,
    ) -> &mut Self {
        match ok {
            Ok(()) => self.step(f),
            Err(e) => {
                self.error.get_or_insert(e);
                self
            }
        }
    }

    /// Rows per page when the client names no size (default 20).
    pub fn page_size(&mut self, n: usize) -> &mut Self {
        self.step(move |vs| vs.page_size(n))
    }

    /// The largest page a client may ask for (default 100).
    pub fn max_page_size(&mut self, n: usize) -> &mut Self {
        self.step(move |vs| vs.max_page_size(n))
    }

    /// The deepest row `?page=` or `?offset=` may skip to; `0` lifts the cap.
    pub fn max_offset(&mut self, n: usize) -> &mut Self {
        self.step(move |vs| vs.max_offset(n))
    }

    /// `false` skips the `COUNT(*)` of each list; `count` is then `null`.
    pub fn count(&mut self, on: bool) -> &mut Self {
        self.step(move |vs| vs.count(on))
    }

    /// `?limit=&offset=` pages.
    pub fn limit_offset_pagination(&mut self) -> &mut Self {
        self.step(ViewSet::limit_offset_pagination)
    }

    /// `?cursor=` pages by `field`, rising: no `COUNT(*)`, and as fast on the
    /// last page as on the first. The view must serve `field` and the primary
    /// key; `field` is a NOT NULL integer, date, timestamp, uuid or text.
    pub fn cursor_pagination(&mut self, field: &str) -> &mut Self {
        self.cursor(field, false)
    }

    /// [`Self::cursor_pagination`], newest or largest first.
    pub fn cursor_pagination_desc(&mut self, field: &str) -> &mut Self {
        self.cursor(field, true)
    }

    fn cursor(&mut self, field: &str, desc: bool) -> &mut Self {
        match self.cursor_field(field) {
            Ok(name) if desc => self.step(move |vs| vs.cursor_pagination_desc(name)),
            Ok(name) => self.step(move |vs| vs.cursor_pagination(name)),
            Err(e) => {
                self.error.get_or_insert(e);
                self
            }
        }
    }

    fn cursor_field(&self, field: &str) -> Result<&'static str, DynModelError> {
        self.model.check_fields(&[field])?;
        let name = self.model.check_plain(field)?.name;
        let bad = |why: String| DynModelError::Cursor {
            field: name.to_owned(),
            why,
        };
        seam::check_cursor_field(self.model.schema(), name).map_err(bad)?;
        for need in [name, self.model.key()?.name] {
            if !self.fields.iter().any(|f| f == need) {
                return Err(bad(format!("the view does not serve `{need}`")));
            }
        }
        Ok(name)
    }

    /// The default order; `true` is descending. The primary key breaks ties.
    pub fn ordering(&mut self, order: &[(&str, bool)]) -> &mut Self {
        let names: Vec<&str> = order.iter().map(|(f, _)| *f).collect();
        let ok = self.model.check_sortable(&names);
        let order: Vec<(String, bool)> = order.iter().map(|&(f, d)| (f.to_owned(), d)).collect();
        self.checked(ok, move |vs| {
            let order: Vec<(&str, bool)> = order.iter().map(|(f, d)| (f.as_str(), *d)).collect();
            vs.ordering(&order)
        })
    }

    /// Requests per table, action, tenant and signed-in user, else per IP.
    /// Counted in the app's shared cache when there is one, else in this
    /// process. With a shared cache, two `DynRouter`s over the same table name
    /// share one limit.
    pub fn throttle(&mut self, throttle: ViewSetThrottle) -> &mut Self {
        self.step(move |vs| vs.throttle(throttle))
    }

    /// The same limit for every action: `max` requests per `window_secs`.
    pub fn throttle_all(&mut self, max: u32, window_secs: u64) -> &mut Self {
        self.throttle(ViewSetThrottle::all(max, window_secs))
    }

    /// Mount no route for `action`: it answers 405.
    pub fn without(&mut self, action: WriteAction) -> &mut Self {
        self.step(move |vs| vs.without(action))
    }

    /// Most rows one `POST` of a JSON array may create (default 1000).
    pub fn max_bulk_create(&mut self, n: usize) -> &mut Self {
        self.step(move |vs| vs.max_bulk_create(n))
    }

    /// Serve only the rows this filter allows. It adds to `owned_by` and to
    /// earlier filters. A write that would leave a row outside it answers 403.
    pub fn filter_backend(&mut self, backend: impl ViewSetFilter + Clone) -> &mut Self {
        self.filters_rows = true;
        self.step(move |vs| vs.filter_backend(backend.clone()))
    }
}
