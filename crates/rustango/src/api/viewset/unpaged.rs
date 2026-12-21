//! A list that answers with every row at once.

use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::json;

use super::{json_error, json_server_error, render_admitted, render_list};
use super::{AcquiredConn, PaginationStyle, Related, ViewSet, ViewSetState};
use crate::core::SelectQuery;

/// The most rows [`ViewSet::unpaged`] may be given.
const MAX_UNPAGED_ROWS: usize = 10_000;

impl ViewSet {
    /// Answer a list with every row in `results`, for a short table such as
    /// countries or settings. The client then pages nothing: `?page=` and the
    /// page size do nothing. Filters, search and ordering work as before.
    ///
    /// When more than `max_rows` rows match, the answer is a `400`, never a
    /// list with rows missing.
    ///
    /// # Panics
    /// If `max_rows` is 0 or over 10 000. At mount, with cursor or
    /// limit/offset pagination.
    #[must_use]
    pub fn unpaged(mut self, max_rows: usize) -> Self {
        assert!(
            (1..=MAX_UNPAGED_ROWS).contains(&max_rows),
            "ViewSet `{}`: unpaged({max_rows}): use 1 to {MAX_UNPAGED_ROWS} rows; page a longer list",
            self.schema.table
        );
        self.unpaged = Some(max_rows);
        self
    }

    pub(super) fn assert_unpaged_alone(&self) {
        assert!(
            self.unpaged.is_none() || matches!(self.pagination, PaginationStyle::PageNumber),
            "ViewSet `{}`: unpaged(..) sends every row, so it cannot go with cursor or \
             limit/offset pagination; keep one of them",
            self.schema.table
        );
    }
}

/// Every row `q` selects, up to `max`.
pub(super) async fn list(
    state: &ViewSetState,
    (acq, parts, related): (&mut AcquiredConn, &Parts, &Related),
    (mut q, hooked): (SelectQuery, bool),
    fields: &[&'static crate::core::FieldSchema],
    max: usize,
) -> Response {
    // One more than may be sent tells "all of them" from "too many".
    q.limit = Some(i64::try_from(max).unwrap_or(i64::MAX).saturating_add(1));
    let rows = if hooked {
        render_admitted(state, (acq, parts, related), q, fields).await
    } else {
        render_list(acq, (&q, related), fields).await
    };
    match rows {
        Ok(rows) if rows.len() > max => json_error(
            StatusCode::BAD_REQUEST,
            &format!("this list has more than {max} rows; narrow it with filters"),
        ),
        Ok(rows) => state.vs.page_response(json!({ "count": rows.len() }), rows),
        Err(e) => json_server_error("viewset::list", &e),
    }
}
