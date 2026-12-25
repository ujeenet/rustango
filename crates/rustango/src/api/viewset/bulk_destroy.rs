//! `DELETE` on the collection: many rows by key in one transaction, all or
//! nothing unless the app's hook says to skip the missing ones.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::State;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{json, Value};

use super::hooked::{give_up, AppCode};
use super::item_key::{self, key_json, key_text};
use super::write_hooks::{Event, Failed, OnMissing};
use super::{destroy_failure, enter, json_error, json_server_error, no_content, perm_refusal};
use super::{pk_field_or_500, read_capped, scope_filters, spend_throttle, wrote};
use super::{AcquiredConn, ThrottleClient, ViewSet, ViewSetState, WriteAction};
use crate::auth::object_permissions::Verdict;
use crate::core::{FieldSchema, Filter, Op, SelectQuery, SqlValue, WhereExpr};
use crate::fk_target::narrow;

/// The most keys [`ViewSet::bulk_destroy`] may allow.
const MAX_BULK_DESTROY: usize = 1000;

type Denied = [(
    &'static str,
    crate::auth::object_permissions::cascade::Cascaded,
)];

impl ViewSet {
    /// Let `DELETE <prefix>?id__in=1,2,3` delete up to `max` rows at once
    /// (at most 1 000). The keys may also come as a JSON array body, as long
    /// lists do not fit a URL. With a [`Self::lookup_field`] they are its values.
    ///
    /// All rows are locked and judged first, then deleted as one set, in one
    /// transaction. A row the caller may see but not delete is a `403` and
    /// nothing is deleted. A missing or hidden key is a `404` and nothing is
    /// deleted, unless [`WriteHooks::missing_on_bulk_delete`](super::WriteHooks::missing_on_bulk_delete)
    /// answers [`OnMissing::Skip`]: then the rest goes, and the answer is
    /// `200` with `{"deleted": [..], "missing": [..]}`. Otherwise `204`.
    ///
    /// # Panics
    /// At mount, when `max` is 0 or over 1 000, delete is not mounted, on a
    /// singleton, or when the model's delete audit cannot run in a transaction.
    #[must_use]
    pub fn bulk_destroy(mut self, max: usize) -> Self {
        self.bulk_destroy = Some(max);
        self
    }

    pub(super) fn bulk_destroys(&self) -> bool {
        self.bulk_destroy.is_some()
            && self.mounts(WriteAction::Destroy)
            && !self.item.is_singleton()
    }

    pub(super) fn assert_bulk_fits(&self) {
        let Some(max) = self.bulk_destroy else {
            return;
        };
        let table = self.schema.table;
        assert!(
            (1..=MAX_BULK_DESTROY).contains(&max),
            "ViewSet `{table}`: bulk_destroy({max}) takes 1 to {MAX_BULK_DESTROY} keys"
        );
        assert!(
            self.mounts(WriteAction::Destroy) && !self.item.is_singleton(),
            "ViewSet `{table}`: bulk_destroy needs the delete route; drop read_only, \
             without(Destroy) or singleton"
        );
        if crate::orm::audit::outside_tx(self.schema, false, true).is_some() {
            panic!(
                "ViewSet `{table}`: its delete audit is written outside the transaction, so a \
                 bulk delete cannot undo it. Derive the model with #[rustango(audit(..))], or \
                 drop bulk_destroy"
            );
        }
    }
}

pub(super) async fn handle(
    State(state): State<Arc<ViewSetState>>,
    req: axum::extract::Request,
) -> Response {
    let (parts, body, acq) =
        match enter(&state, req, state.vs.perms.destroy_need(), "destroy").await {
            Ok(x) => x,
            Err(resp) => return resp,
        };
    let keys = match keys_of(&state, &parts, body).await {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    // One throttle unit per row, spent before the transaction.
    if let Some(rule) = state.vs.throttle.destroy {
        if keys.len() > rule.max as usize {
            let msg = format!(
                "bulk delete of {} rows exceeds the destroy throttle of {} per window",
                keys.len(),
                rule.max
            );
            return json_error(StatusCode::PAYLOAD_TOO_LARGE, &msg);
        }
        let extra = u32::try_from(keys.len().saturating_sub(1)).unwrap_or(u32::MAX);
        let client = ThrottleClient::new(state.vs.throttle.key, &parts, &acq.scope);
        if let Some(resp) = spend_throttle(&state, "destroy", &client, extra).await {
            return resp;
        }
    }
    let keys = match stored(&state, &acq, keys).await {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    let pool = acq.pool.clone();
    let delete = destroy(&state, parts, acq, &keys);
    state.with_links(&pool, delete).await
}

async fn destroy(
    state: &Arc<ViewSetState>,
    parts: axum::http::request::Parts,
    acq: AcquiredConn,
    keys: &[(SqlValue, Option<SqlValue>)],
) -> Response {
    let schema = state.vs.schema;
    // Read before the transaction holds a connection.
    let denied = match schema.soft_delete_column {
        Some(_) => Vec::new(),
        None => match state.cascade_denied(&parts, &acq).await {
            Ok(d) => d,
            Err(refused) => return perm_refusal(refused, &parts),
        },
    };
    let app = AppCode::of(state, &acq, &parts, (None, crate::core::WriteKind::Update));
    let scope = scope_filters(state, &parts, &HashMap::new());
    let bulk = Bulk {
        state,
        parts: &parts,
        scope: &scope,
        keys,
        denied: &denied,
        app: app.as_ref(),
    };
    let mut retry = app.is_some() && !crate::sql::in_atomic(&acq.pool);
    loop {
        let mut tx = match crate::sql::write_tx(&acq.pool).await {
            Ok(tx) => tx,
            Err(e) => {
                return Failed::read(app.is_some(), "viewset::bulk_destroy::begin", &e)
                    .into_response()
            }
        };
        let mut after = Vec::new();
        let failed = match bulk.attempt(&mut tx, &mut after).await {
            Ok(missing) => match crate::sql::commit_then(&acq.pool, tx, after).await {
                Ok(()) => {
                    wrote(state);
                    return bulk.answer(&missing);
                }
                Err(e) => return destroy_failure(app.is_some(), &e).into_response(),
            },
            Err(failed) => failed,
        };
        if app.is_none() {
            let _ = tx.rollback().await;
            return failed.into_response();
        }
        if let Err(resp) = give_up(tx, failed, &mut retry).await {
            return resp;
        }
    }
}

/// The keys a bulk delete names, parsed and counted once: from `<key>__in`,
/// or a JSON array body. Anything else is a `400`.
async fn keys_of(
    state: &ViewSetState,
    parts: &Parts,
    body: axum::body::Body,
) -> Result<Vec<SqlValue>, Response> {
    let bad = |msg: &str| json_error(StatusCode::BAD_REQUEST, msg);
    let field = state.vs.key_field().ok_or_else(|| bad("no key"))?;
    let param = format!("{}__in", field.name);
    let query = axum::extract::Query::<Vec<(String, String)>>::try_from_uri(&parts.uri)
        .map(|q| q.0)
        .map_err(|_| bad("malformed query string"))?;
    let body = read_capped(parts, body)
        .await
        .map_err(super::BodyError::into_response)?;
    let mut raws: Vec<String> = Vec::new();
    for (k, v) in &query {
        if *k != param {
            return Err(bad(&format!("a bulk delete takes only `{param}`")));
        }
        raws.extend(v.split(',').map(|s| s.trim().to_owned()));
    }
    if !body.is_empty() {
        if !query.is_empty() {
            return Err(bad(&format!(
                "name the keys in `{param}` or in the body, not both"
            )));
        }
        let Ok(Value::Array(items)) = serde_json::from_slice::<Value>(&body) else {
            return Err(bad("the body is a JSON array of keys"));
        };
        for item in &items {
            raws.push(key_text(item).ok_or_else(|| bad("a key is a number or a string"))?);
        }
    }
    if raws.is_empty() || raws.iter().any(String::is_empty) {
        return Err(bad(&format!(
            "name the rows to delete with `{param}=a,b` or a JSON array body"
        )));
    }
    let max = state.vs.bulk_destroy.unwrap_or(MAX_BULK_DESTROY);
    let (mut keys, mut seen) = (Vec::new(), HashSet::new());
    for raw in &raws {
        let key = crate::forms::parse_pk_string(field, raw).map_err(|e| bad(&e.to_string()))?;
        if seen.insert(key.to_display_string()) {
            if keys.len() == max {
                return Err(bad(&format!("a bulk delete takes at most {max} keys")));
            }
            keys.push(key);
        }
    }
    Ok(keys)
}

/// Each key with the form its row stores it in (a SQLite UUID may be text);
/// `None` when it names no row, or several.
async fn stored(
    state: &ViewSetState,
    acq: &AcquiredConn,
    keys: Vec<SqlValue>,
) -> Result<Vec<(SqlValue, Option<SqlValue>)>, Response> {
    let field = state.vs.key_field().expect("checked by keys_of");
    let raws: Vec<String> = keys.iter().map(|k| k.to_display_string()).collect();
    let pairs = keys
        .iter()
        .cloned()
        .zip(raws.iter().map(String::as_str))
        .collect();
    let found = crate::sql::stored_keys(&acq.pool, state.vs.schema, field, pairs)
        .await
        .map_err(|e| json_server_error("viewset::bulk_destroy", &e))?;
    Ok(keys.into_iter().zip(found).collect())
}

/// One bulk delete, ready to run in a transaction, again if need be.
struct Bulk<'a> {
    state: &'a ViewSetState,
    parts: &'a Parts,
    scope: &'a [WhereExpr],
    /// Each key as sent, and as its row stores it.
    keys: &'a [(SqlValue, Option<SqlValue>)],
    denied: &'a Denied,
    app: Option<&'a AppCode<'a>>,
}

/// The keys deleted, and those skipped as missing.
type Outcome = (Vec<SqlValue>, Vec<SqlValue>);

impl Bulk<'_> {
    /// Lock and judge every row, then delete them as one set: `Ok` with the
    /// deleted and the skipped keys.
    async fn attempt(
        &self,
        tx: &mut crate::sql::PoolTx<'static>,
        after: &mut Vec<crate::sql::AfterCommit>,
    ) -> Result<Outcome, Failed> {
        let (state, parts, hooked) = (self.state, self.parts, self.app.is_some());
        let schema = state.vs.schema;
        let pk_field = pk_field_or_500(state)?;
        let key_field = state.vs.key_field().unwrap_or(pk_field);
        let stored: Vec<SqlValue> = self.keys.iter().filter_map(|(_, s)| s.clone()).collect();
        // In key order, so two bulk deletes lock their shared rows alike.
        let mut q = SelectQuery::new(schema);
        q.where_clause = narrow(
            WhereExpr::Predicate(Filter::new(
                key_field.column,
                Op::In,
                SqlValue::List(stored),
            )),
            self.scope.to_vec(),
        );
        q.order_by = schema.with_pk_tiebreak(Vec::new());
        let judged = state
            .vs
            .hooks
            .judge_locked_rows(tx, parts, q, Some("delete"))
            .await
            .map_err(|e| Failed::read(hooked, "viewset::bulk_destroy::read", &e))?;
        let rows = RowsByKey::new(&judged, key_field);
        let (mut deleted, mut pks, mut missing) = (Vec::new(), Vec::new(), Vec::new());
        let mut taken = HashSet::new();
        for (key, stored) in self.keys {
            match stored.as_ref().and_then(|_| rows.get(key)) {
                Some((_, (_, Verdict::Refused))) => {
                    return Err(json_error(StatusCode::FORBIDDEN, "forbidden").into())
                }
                Some((i, (row, Verdict::Allowed))) => {
                    // Two spellings of a case-insensitive key name one row.
                    if !taken.insert(i) {
                        continue;
                    }
                    let pk = crate::auth::object_permissions::row_pk(row, pk_field)
                        .ok_or_else(|| json_server_error("viewset::bulk_destroy", &"no key"))?;
                    pks.push(pk);
                    deleted.push(key.clone());
                }
                _ => missing.push(key.clone()),
            }
        }
        let mut budget = self.app.map(AppCode::budget);
        if !missing.is_empty() {
            let skip = match (self.app, &mut budget) {
                (Some(app), Some(budget)) => {
                    app.missing(budget, (&mut *tx, &mut *after), &missing)
                        .await?
                }
                _ => OnMissing::Stop,
            };
            if skip != OnMissing::Skip {
                return Err(json_error(StatusCode::NOT_FOUND, "not found").into());
            }
        }
        if pks.is_empty() {
            return Ok((deleted, missing));
        }
        self.remove(tx, after, (pk_field, &pks), budget.as_mut())
            .await?;
        Ok((deleted, missing))
    }

    /// Delete the rows `pks` as one set, with the app's hooks around each.
    async fn remove(
        &self,
        tx: &mut crate::sql::PoolTx<'static>,
        after: &mut Vec<crate::sql::AfterCommit>,
        (pk_field, pks): (&'static FieldSchema, &[SqlValue]),
        mut budget: Option<&mut super::write_hooks::Budget>,
    ) -> Result<(), Failed> {
        let (state, parts, hooked) = (self.state, self.parts, self.app.is_some());
        let schema = state.vs.schema;
        let by_pk = WhereExpr::Predicate(Filter::new(
            pk_field.column,
            Op::In,
            SqlValue::List(pks.to_vec()),
        ));
        let left = crate::core::CountQuery::new(schema, by_pk.clone());
        let rows = narrow(by_pk.clone(), self.scope.to_vec());
        let app = self.app.filter(|a| a.has_hooks());
        let mut old = Vec::new();
        if let (Some(app), Some(budget)) = (app, budget.as_deref_mut()) {
            for pk in pks {
                let q = SelectQuery::by_pk(schema, pk_field.column, pk.clone());
                let row = app.load(tx, &q).await?;
                let mut none = Vec::new();
                let on = (&mut *tx, &mut *after);
                app.hook(
                    Event::BeforeDelete,
                    budget,
                    on,
                    (row.as_deref(), Some(pk), &[]),
                    &mut none,
                )
                .await?;
                old.push(row);
            }
        }
        // A soft-delete model stamps its column, as one delete does.
        let stamp = schema.soft_delete_column.map(|col| {
            let mut query = crate::orm::soft_delete::__mark_query(
                schema,
                col,
                pk_field.column,
                SqlValue::Null,
                Some(chrono::Utc::now()),
            );
            if let WhereExpr::And(terms) = &mut query.where_clause {
                terms[0] = by_pk.clone();
            }
            query.where_clause = narrow(query.where_clause, self.scope.to_vec());
            query
        });
        if stamp.is_none() {
            let refusal = crate::auth::object_permissions::cascade::cascade_refusal(
                tx,
                (parts, state.vs.hooks),
                schema,
                rows.clone(),
                self.denied,
            );
            let refused = refusal
                .await
                .map_err(|e| Failed::read(hooked, "viewset::bulk_destroy::cascade", &e))?;
            if let Some((table, how)) = refused {
                let msg =
                    crate::auth::object_permissions::cascade::refusal_message(table, how.perm());
                return Err(json_error(StatusCode::FORBIDDEN, &msg).into());
            }
        }
        let n = crate::orm::audit::remove_rows_tx(tx, schema, (rows, by_pk), stamp.as_ref())
            .await
            .map_err(|e| destroy_failure(hooked, &e))?;
        // MySQL and SQLite do not count a row a cascade from its parent took
        // first, so a short count asks whether any selected row is left.
        if usize::try_from(n).unwrap_or(0) != pks.len() {
            let left = match stamp {
                Some(_) => 1,
                None => crate::sql::count_rows_on(&mut *tx, &left)
                    .await
                    .map_err(|e| Failed::read(hooked, "viewset::bulk_destroy::left", &e))?,
            };
            if left != 0 {
                return Err(json_error(StatusCode::NOT_FOUND, "not found").into());
            }
        }
        if let (Some(app), Some(budget)) = (app, budget) {
            for (pk, row) in pks.iter().zip(&old) {
                let mut none = Vec::new();
                let on = (&mut *tx, &mut *after);
                app.hook(
                    Event::AfterDelete,
                    budget,
                    on,
                    (row.as_deref(), Some(pk), &[]),
                    &mut none,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// `204`, or `200` naming what was deleted and what was skipped.
    fn answer(&self, (deleted, missing): &Outcome) -> Response {
        if missing.is_empty() {
            return no_content();
        }
        let keys = |v: &[SqlValue]| v.iter().map(key_json).collect::<Vec<_>>();
        let body = json!({ "deleted": keys(deleted), "missing": keys(missing) });
        self.state.vs.success(StatusCode::OK, body)
    }
}

/// The judged rows by the key that names each: exact, so `Hello` names no
/// `hello` row whatever the collation, and then by lowercase where the field
/// [ignores case](item_key::ignores_case).
struct RowsByKey<'a> {
    judged: &'a [(Value, Verdict)],
    exact: HashMap<String, usize>,
    lower: HashMap<String, usize>,
}

impl<'a> RowsByKey<'a> {
    fn new(judged: &'a [(Value, Verdict)], field: &'static FieldSchema) -> Self {
        let mut rows = Self {
            judged,
            exact: HashMap::new(),
            lower: HashMap::new(),
        };
        let any_case = item_key::ignores_case(field);
        for (i, (row, _)) in judged.iter().enumerate() {
            let text = row.get(field.name).and_then(key_text);
            let Some(Ok(key)) = text.map(|t| crate::forms::parse_pk_string(field, &t)) else {
                continue;
            };
            let key = key.to_display_string();
            if any_case {
                rows.lower.insert(key.to_lowercase(), i);
            }
            rows.exact.insert(key, i);
        }
        rows
    }

    /// The row `key` names, with its place among the judged ones.
    fn get(&self, key: &SqlValue) -> Option<(usize, &'a (Value, Verdict))> {
        let key = key.to_display_string();
        let i = self
            .exact
            .get(&key)
            .or_else(|| self.lower.get(&key.to_lowercase()))?;
        Some((*i, &self.judged[*i]))
    }
}
