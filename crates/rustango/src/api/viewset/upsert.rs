//! `PUT` that creates a missing row: who may, and the create it runs.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;

use super::item_key::{find, key_json, Found};
use super::ViewSetState;
use super::{body_types, create_hooks, create_one, create_prep, extract_create_body, json_error};
use super::{json_server_error, perm_refusal, spend_throttle, write_json};
use super::{AcquiredConn, BodyError, CreateBody, Encoding, NewAt, PermOutcome, ThrottleClient};
use crate::core::{SqlValue, WriteKind};

/// A JSON body that leaves the key out takes it from the URL, so one body
/// both creates and replaces.
pub(super) fn with_url_key(
    state: &ViewSetState,
    raw: Option<&str>,
    body: Result<Bytes, BodyError>,
) -> Result<Bytes, BodyError> {
    let (Some(field), Some(raw), Ok(bytes)) = (state.vs.key_field(), raw, &body) else {
        return body;
    };
    let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_slice(bytes) else {
        return body;
    };
    if state.vs.item.is_singleton() || obj.contains_key(field.name) {
        return body;
    }
    let Ok(key) = crate::forms::parse_pk_string(field, raw) else {
        return body;
    };
    obj.insert(field.name.to_owned(), key_json(&key));
    serde_json::to_vec(&obj).map_or(body, |v| Ok(Bytes::from(v)))
}

/// What the caller of an upserting `PUT` may do, read before any lookup.
pub(super) struct PutRights {
    update: PermOutcome,
    create: bool,
}

impl PutRights {
    /// Either codename lets the request on; neither is the update's refusal.
    pub(super) async fn of(
        state: &ViewSetState,
        parts: &Parts,
        acq: &mut AcquiredConn,
    ) -> Result<Self, Response> {
        let update = state
            .check_perm(state.vs.perms.update_need(), parts, acq)
            .await;
        match state
            .check_perm(state.vs.perms.create_need(), parts, acq)
            .await
        {
            PermOutcome::Allow => Ok(Self {
                update,
                create: true,
            }),
            created @ PermOutcome::Unavailable(_) => Err(perm_refusal(created, parts)),
            _ if matches!(update, PermOutcome::Allow) => Ok(Self {
                update,
                create: false,
            }),
            _ => Err(perm_refusal(update, parts)),
        }
    }

    /// The row exists: replacing it needs the update codename.
    pub(super) fn to_update(self, parts: &Parts) -> Result<(), Response> {
        match self.update {
            PermOutcome::Allow => Ok(()),
            refused => Err(perm_refusal(refused, parts)),
        }
    }
}

/// How an upserting `PUT` on a missing row ended.
pub(super) enum Put {
    Done(Response),
    /// Another request created the row first: replace it.
    Update(SqlValue),
}

/// Create the row `key` names from `body`, under the create's rules.
pub(super) async fn create(
    state: &Arc<ViewSetState>,
    (parts, acq): (&Parts, &mut AcquiredConn),
    rights: &PutRights,
    (key, raw): (Option<SqlValue>, Option<&str>),
    body: &Result<Bytes, BodyError>,
) -> Put {
    if !rights.create {
        return Put::Done(json_error(StatusCode::NOT_FOUND, "not found"));
    }
    if state.vs.throttle.create.is_some() {
        let client = ThrottleClient::new(state.vs.throttle.key, parts, &acq.scope);
        if let Some(resp) = spend_throttle(state, "create", &client, 1).await {
            return Put::Done(resp);
        }
    }
    let resp = match create_row(state, (parts, acq), key, body).await {
        Ok(resp) | Err(resp) => resp,
    };
    // A unique clash or a deadlock may be a create that lost the race:
    // the key read again decides. An outer block's transaction is gone.
    let lost = match resp.status() {
        StatusCode::CONFLICT | StatusCode::SERVICE_UNAVAILABLE => !crate::sql::in_atomic(&acq.pool),
        _ => false,
    };
    if lost {
        match find(state, acq, parts, raw, true).await {
            Ok(Found::Row(pk)) => return Put::Update(pk),
            Ok(Found::Missing(_)) => {}
            Err(resp) => return Put::Done(resp),
        }
    }
    Put::Done(resp)
}

async fn create_row(
    state: &Arc<ViewSetState>,
    (parts, acq): (&Parts, &mut AcquiredConn),
    key: Option<SqlValue>,
    body: &Result<Bytes, BodyError>,
) -> Result<Response, Response> {
    let kind = WriteKind::Insert;
    let (read_back, write_set) = create_prep(state, parts, acq).await?;
    let (app, add_hooks) = create_hooks(state, acq, parts, &write_set)?;
    // A singleton's row is its pins: a unique one keeps it single.
    if state.vs.item.is_singleton()
        && !write_set
            .pinned
            .iter()
            .any(|(f, _)| f.unique || f.primary_key)
    {
        return Err(json_server_error(
            "viewset::singleton",
            &format!(
                "`{}`: a singleton creates by PUT only when a filter backend pins a unique field",
                state.vs.schema.table
            ),
        ));
    }
    let bytes = body.clone().map_err(BodyError::into_response)?;
    let typed = Some(body_types(state, kind));
    let created = extract_create_body(parts, Body::from(bytes), typed, state.vs.bodies)
        .await
        .map_err(BodyError::into_response)?;
    let CreateBody::Single(form, json) = created else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "PUT takes one object, not a list",
        ));
    };
    let encoding = if json.is_some() {
        Encoding::Json
    } else {
        Encoding::Form
    };
    let key_field = state.vs.key_field().filter(|_| key.is_some());
    let json = write_json(state, kind, &form, json);
    let pk_field = super::pk_field_or_500(state)?;
    let url = crate::http::urls::original_uri(&parts.uri, &parts.extensions)
        .path()
        .to_owned();
    let at = NewAt::Put {
        url: &url,
        key: key_field.zip(key),
    };
    let checks = (&write_set, &add_hooks, app.as_ref());
    let body = (&form, &json, encoding);
    Ok(create_one(state, acq, checks, body, pk_field, &read_back, at).await)
}
