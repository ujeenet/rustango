//! Writes that run app code in their transaction: one attempt, its repeat
//! after a deadlock, and the checks made again on what the app stored.

use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use serde_json::{json, Value};

use super::links::{audited_new, SentLinks};
use super::write_hooks::{Budget, Call, Event, Failed, HookCaller, Hooked, OnMissing};
use super::write_hooks::{StoredRow, Values};
use super::{json_error, AcquiredConn, Bridged, ClaimFailed, RoutingClaims, ViewSetState};
use super::{WriteSet, WrittenRow};
use crate::core::{InsertQuery, SelectQuery, SqlValue, WriteKind};
use crate::fk_target;
use crate::sql::{AfterCommit, PoolTx, WriteTx};

/// The app code of one write and what it may see.
pub(super) struct AppCode<'a> {
    hooked: &'a Hooked,
    /// The serializer, when it has a `validate_in` check.
    check: Option<&'a Bridged>,
    parts: &'a Parts,
    caller: HookCaller,
    locked: Vec<(&'static str, &'static str)>,
}

impl<'a> AppCode<'a> {
    /// `None` when this write needs no transaction of its own: no app code,
    /// and no links to store with the row.
    pub(super) fn of(
        state: &'a ViewSetState,
        acq: &AcquiredConn,
        parts: &'a Parts,
        (write_set, kind): (Option<&'a WriteSet>, WriteKind),
    ) -> Option<Self> {
        let hooked = &state.vs.hooked;
        let check = write_set
            .and_then(|w| w.bridge.as_ref())
            .filter(|b| b.checks_in_tx());
        let links = write_set.is_some_and(|w| !w.links.is_empty());
        if hooked.bridge.is_none() && check.is_none() && !links {
            return None;
        }
        let caller = ViewSetState::caller(parts, acq).ok().flatten();
        Some(Self {
            hooked,
            check,
            parts,
            caller: caller.map_or_else(HookCaller::default, |c| HookCaller {
                user_id: Some(c.id),
                superuser: c.is_superuser,
            }),
            locked: write_set.map_or_else(Vec::new, |w| w.locked_for_hooks(kind)),
        })
    }

    pub(super) fn has_hooks(&self) -> bool {
        self.hooked.bridge.is_some()
    }

    pub(super) fn budget(&self) -> Budget {
        Budget::new(self.hooked.limit)
    }

    /// The stored row as the app's model, read in `tx`; its lock is held.
    pub(super) async fn load(
        &self,
        tx: &mut PoolTx<'static>,
        q: &SelectQuery,
    ) -> Result<Option<Box<StoredRow>>, Failed> {
        let Some(bridge) = &self.hooked.bridge else {
            return Ok(None);
        };
        bridge
            .load(tx, q)
            .await
            .map_err(|e| Failed::query("viewset::write_hooks::old", &e))
    }

    /// Run the `event` hook, if the app has hooks.
    pub(super) async fn hook(
        &self,
        event: Event,
        budget: &mut Budget,
        (tx, after): (&mut PoolTx<'static>, &mut Vec<AfterCommit>),
        (old, key, links): (Option<&StoredRow>, Option<&SqlValue>, &[SentLinks]),
        values: &mut Values,
    ) -> Result<(), Failed> {
        let Some(bridge) = &self.hooked.bridge else {
            return Ok(());
        };
        let call = Call {
            parts: self.parts,
            caller: self.caller,
            locked: &self.locked,
            old,
            key,
            links,
            values,
            settable: matches!(event, Event::BeforeSave),
            tx,
            after,
        };
        budget.run(bridge.call(event, call)).await
    }

    /// Ask the app what a bulk delete does about `keys` it cannot reach.
    pub(super) async fn missing(
        &self,
        budget: &mut Budget,
        (tx, after): (&mut PoolTx<'static>, &mut Vec<AfterCommit>),
        keys: &[SqlValue],
    ) -> Result<OnMissing, Failed> {
        let Some(bridge) = &self.hooked.bridge else {
            return Ok(OnMissing::Stop);
        };
        let mut values = Values::new();
        let call = Call {
            parts: self.parts,
            caller: self.caller,
            locked: &self.locked,
            old: None,
            key: None,
            links: &[],
            values: &mut values,
            settable: false,
            tx,
            after,
        };
        budget.run(bridge.missing(call, keys)).await
    }

    /// Run the serializer's `validate_in` on `body`, over the row `stored`
    /// selects on a PATCH.
    pub(super) async fn check(
        &self,
        budget: &mut Budget,
        tx: &mut PoolTx<'static>,
        key: Option<&SqlValue>,
        body: &Value,
        stored: Option<&SelectQuery>,
    ) -> Result<(), Failed> {
        let Some(bridge) = self.check else {
            return Ok(());
        };
        let on = (self.parts, self.caller, key);
        budget.run(bridge.check_in_tx(tx, on, body, stored)).await
    }
}

/// End a failed attempt: undo it, then `Ok` to run it once more, or the answer.
/// `retry` is spent by the repeat, and never set inside an outer block: its
/// transaction is gone with the deadlock.
pub(super) async fn give_up(tx: WriteTx, failed: Failed, retry: &mut bool) -> Result<(), Response> {
    if matches!(failed, Failed::TimedOut) {
        drop(tx);
        return Err(failed.into_response());
    }
    let _ = tx.rollback().await;
    if matches!(failed, Failed::Deadlock(_)) && std::mem::take(retry) {
        return Ok(());
    }
    Err(failed.into_response())
}

/// One row of a create: its body as the serializer read it, its values and
/// the links it sends.
pub(super) struct NewRow<'a> {
    pub(super) json: &'a Value,
    pub(super) values: Values,
    pub(super) links: Vec<SentLinks>,
}

/// Insert `rows` in one transaction with the app's code around them.
pub(super) async fn save_new(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    app: &AppCode<'_>,
    (write_set, add_hooks): (&WriteSet, &WrittenRow),
    (rows, bulk): (&[NewRow<'_>], bool),
    pk_field: &'static crate::core::FieldSchema,
) -> Result<Vec<SqlValue>, Response> {
    let mut retry = !crate::sql::in_atomic(&acq.pool);
    loop {
        let mut tx = RoutingClaims::begin_open(state.vs.schema.table, &acq.pool)
            .await
            .map_err(|e| Failed::query("viewset::create::begin", &e).into_response())?;
        let mut after = Vec::new();
        let on = (&mut *tx, &mut after);
        let checks = (write_set, add_hooks);
        let saved = insert_all(state, acq, app, checks, on, (rows, bulk), pk_field).await;
        match saved {
            Ok(pks) => {
                crate::sql::commit_then(&acq.pool, tx, after)
                    .await
                    .map_err(|e| {
                        Failed::write("viewset::create::commit", &e, None).into_response()
                    })?;
                super::wrote(state);
                return Ok(pks);
            }
            Err(failed) => give_up(tx, failed, &mut retry).await?,
        }
    }
}

async fn insert_all(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    app: &AppCode<'_>,
    (write_set, add_hooks): (&WriteSet, &WrittenRow),
    (tx, after): (&mut PoolTx<'static>, &mut Vec<AfterCommit>),
    (rows, bulk): (&[NewRow<'_>], bool),
    pk_field: &'static crate::core::FieldSchema,
) -> Result<Vec<SqlValue>, Failed> {
    let model = state.vs.schema;
    let bridge = write_set.bridge.as_ref();
    let entry = |i: usize| bulk.then_some(i);
    let mut budget = app.budget();
    let sent: Vec<&[SentLinks]> = rows.iter().map(|r| &r.links[..]).collect();
    write_set
        .check_new_links(&acq.pool, tx, &sent, bulk)
        .await?;
    for row in rows {
        app.check(&mut budget, tx, None, row.json, None).await?;
    }
    let mut values: Vec<Values> = rows.iter().map(|r| r.values.clone()).collect();
    for (v, &links) in values.iter_mut().zip(&sent) {
        let row = (None, None, links);
        app.hook(Event::BeforeSave, &mut budget, (tx, after), row, v)
            .await?;
    }
    // What a hook set passes the same rules as what the client sent.
    let mut claims = Vec::with_capacity(values.len());
    for (i, v) in values.iter_mut().enumerate() {
        write_set
            .check(v)
            .map_err(|e| e.into_response(bridge, entry(i)))?;
        claims.push(RoutingClaims::of(model.table, v, false)?);
    }
    let links: Vec<_> = values
        .iter()
        .map(|values| fk_target::FkWrite {
            values,
            stored: None,
        })
        .collect();
    match write_set
        .first_fk_refusal(acq, Some(&mut *tx), &links)
        .await
    {
        Ok(None) => {}
        Ok(Some((i, e))) => return Err(e.into_response(bridge, entry(i)).into()),
        Err(e) => return Err(Failed::query("viewset::create::fk", &e)),
    }
    let mut pks = Vec::with_capacity(values.len());
    for (i, (v, claim)) in values.iter().zip(&claims).enumerate() {
        let (columns, row) = v.iter().cloned().unzip();
        let query = InsertQuery {
            model,
            columns,
            values: row,
            returning: vec![pk_field.column],
            on_conflict: None,
            generated: vec![],
            table_lock_wait: None,
        };
        let insert = crate::orm::audit::insert_tx_on(tx, &query, pk_field);
        let pk = crate::orm::audit::with_link_changes(audited_new(sent[i]), insert)
            .await
            .map_err(|e| Failed::write("viewset::create", &e, entry(i)))?;
        claim
            .after_write(tx, &pk)
            .await
            .map_err(|e| e.into_failed("viewset::create", entry(i)))?;
        pks.push(pk);
    }
    write_set
        .insert_links((tx, after), &sent, &pks)
        .await
        .map_err(|e| Failed::write("viewset::create::links", &e, None))?;
    for ((v, pk), &links) in values.iter_mut().zip(&pks).zip(&sent) {
        let row = (None, Some(pk), links);
        app.hook(Event::AfterSave, &mut budget, (tx, after), row, v)
            .await?;
    }
    // Last, so nothing the app did can leave a row out of the caller's reach.
    for (i, pk) in pks.iter().enumerate() {
        match add_hooks.admit(tx, model, pk_field, pk.clone()).await {
            Ok(true) => {}
            Ok(false) if bulk => {
                let msg = super::write_hooks::prefixed(Some(i), "forbidden");
                let refused = crate::http::api_errors::ApiError::forbidden(msg);
                return Err(refused
                    .with_details(json!({ "index": i }))
                    .into_response()
                    .into());
            }
            Ok(false) => return Err(json_error(StatusCode::FORBIDDEN, "forbidden").into()),
            Err(e) => return Err(Failed::query("viewset::create::scope", &e)),
        }
    }
    Ok(pks)
}

impl ClaimFailed {
    pub(super) fn into_failed(self, context: &str, entry: Option<usize>) -> Failed {
        let deadlock = self.is_deadlock();
        let resp = self
            .into_failure(context)
            .map_message(|m| super::write_hooks::prefixed(entry, m))
            .into_response();
        if deadlock {
            Failed::Deadlock(resp)
        } else {
            Failed::Answer(resp)
        }
    }
}
