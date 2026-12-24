//! `PUT` that creates a missing row: who may, and the create it runs.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::Value;

use super::item_key::{find, ignores_case, key_json, Found};
use super::{body_types, create_hooks, create_one, create_prep, extract_create_body, json_error};
use super::{json_server_error, perm_refusal, spend_throttle, write_json};
use super::{serializer_public_field_name, ViewSetState, WriteSet};
use super::{AcquiredConn, BodyError, CreateBody, Encoding, NewAt, PermOutcome, ThrottleClient};
use crate::core::{FieldSchema, SqlValue, WriteKind};
use crate::forms::body::{BodyMap, BodyValue};

/// The key a `PUT`'s URL names, by a lookup field or for an upsert. The body
/// may not name another one; an upsert's JSON body may leave it out, so one
/// body both creates and replaces.
pub(super) struct UrlKey {
    field: &'static FieldSchema,
    value: SqlValue,
}

impl UrlKey {
    /// `None` for a singleton, whose URL has no key.
    pub(super) fn of(state: &ViewSetState, raw: Option<&str>) -> Option<Self> {
        if state.vs.item.is_singleton() {
            return None;
        }
        let field = state.vs.key_field()?;
        let value = crate::forms::parse_pk_string(field, raw?).ok()?;
        Some(Self { field, value })
    }

    /// The key's name in a body.
    fn name(&self, write_set: &WriteSet) -> &'static str {
        serializer_public_field_name(write_set.bridge.as_ref(), self.field.name)
            .unwrap_or(self.field.name)
    }

    /// A `400` when the body names another key: a replace never renames its
    /// row. A value that does not read is left to the normal checks.
    pub(super) fn refuse_other(
        &self,
        write_set: &WriteSet,
        form: &BodyMap,
    ) -> Result<(), Response> {
        let name = self.name(write_set);
        let Some(Ok(sent)) = form.get(name).map(|v| v.read(self.field)) else {
            return Ok(());
        };
        let same = match (&sent, &self.value) {
            (SqlValue::String(a), SqlValue::String(b)) if ignores_case(self.field) => {
                a.to_lowercase() == b.to_lowercase()
            }
            (SqlValue::Null, _) => true,
            (a, b) => a == b,
        };
        if same {
            return Ok(());
        }
        let msg = format!("`{name}` must match the URL");
        Err(json_error(StatusCode::BAD_REQUEST, &msg))
    }

    /// Put the key into a parsed JSON body that leaves it out. The members
    /// already read stay as sent: a decimal keeps its digits.
    pub(super) fn complete(
        &self,
        write_set: &WriteSet,
        kind: WriteKind,
        form: &mut BodyMap,
        json: Option<&mut Value>,
    ) {
        let Some(Value::Object(obj)) = json else {
            return;
        };
        let field = self.field;
        let name = self.name(write_set);
        let written = field.accepts_input(kind);
        match form.get(name) {
            None if write_set.is_writable(field.name) => {
                let value = key_json(&self.value);
                if written {
                    form.insert(
                        name.to_owned(),
                        BodyValue::from_json(&value, Some(field), None),
                    );
                }
                obj.insert(name.to_owned(), value);
            }
            // An update never writes the primary key; the URL's own is no stray key.
            Some(sent) if !written && sent.read(field).is_ok_and(|v| v == self.value) => {
                form.remove(name);
            }
            _ => {}
        }
    }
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

/// Create the row `key` names (`raw` in the URL) from `body`, under the create's rules.
pub(super) async fn create(
    state: &Arc<ViewSetState>,
    (parts, acq): (&Parts, &mut AcquiredConn),
    rights: &PutRights,
    (key, raw): (Option<&UrlKey>, Option<&str>),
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
            Ok(Found::Missing) => {}
            Err(resp) => return Put::Done(resp),
        }
    }
    Put::Done(resp)
}

async fn create_row(
    state: &Arc<ViewSetState>,
    (parts, acq): (&Parts, &mut AcquiredConn),
    key: Option<&UrlKey>,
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
    let CreateBody::Single(mut form, mut json) = created else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "PUT takes one object, not a list",
        ));
    };
    if let Some(key) = key {
        key.complete(&write_set, kind, &mut form, json.as_mut());
    }
    let encoding = if json.is_some() {
        Encoding::Json
    } else {
        Encoding::Form
    };
    let json = write_json(state, kind, &form, json);
    let pk_field = super::pk_field_or_500(state)?;
    let url = crate::http::urls::original_uri(&parts.uri, &parts.extensions)
        .path()
        .to_owned();
    let at = NewAt::Put {
        url: &url,
        key: key.map(|k| (k.field, k.value.clone())),
    };
    let checks = (&write_set, &add_hooks, app.as_ref());
    let body = (&form, &json, encoding);
    Ok(create_one(state, acq, checks, body, pk_field, &read_back, at).await)
}
