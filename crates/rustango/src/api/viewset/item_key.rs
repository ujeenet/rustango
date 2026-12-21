//! Where an item route finds its row: the primary key, a lookup field, or
//! the one row the request's scope leaves.

use std::collections::HashMap;

use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::Value;

use super::{json_error, json_server_error, parse_pk_or_400, pk_field_or_500, scope_filters};
use super::{AcquiredConn, ViewSet, ViewSetState, WriteAction};
use crate::core::{FieldSchema, FieldType, Filter, Op, SelectQuery, SqlValue, WhereExpr};
use crate::fk_target::narrow;

/// How the item routes name their row. See [`ViewSet::lookup_field`],
/// [`ViewSet::upsert_on_put`] and [`ViewSet::singleton`].
#[derive(Clone, Copy, Default)]
pub(super) struct ItemKey {
    lookup: Option<&'static FieldSchema>,
    upsert: bool,
    singleton: bool,
}

impl ItemKey {
    /// A singleton has no list, no POST and no DELETE; it creates only by PUT.
    pub(super) fn routes(self, action: WriteAction) -> bool {
        match action {
            _ if !self.singleton => true,
            WriteAction::Update => true,
            WriteAction::Create => self.upsert,
            WriteAction::Destroy => false,
        }
    }

    pub(super) fn is_singleton(self) -> bool {
        self.singleton
    }

    pub(super) fn upserts(self) -> bool {
        self.upsert
    }

    /// The lookup field, when it is not the primary key.
    pub(super) fn lookup(self) -> Option<&'static FieldSchema> {
        self.lookup.filter(|f| !f.primary_key)
    }
}

impl ViewSet {
    /// Find rows by `field` instead of the primary key: `/posts/{pk}` then
    /// reads `/posts/hello-world` for the row whose `slug` is `hello-world`.
    /// The `Location` of a new row uses it too.
    ///
    /// The field must be unique, not null, an integer, text or UUID, and in
    /// the fields every caller sees. The URL text must match exactly: `Hello`
    /// does not find `hello`, on every database. The key is read once, then
    /// the request goes on by primary key.
    ///
    /// # Panics
    /// If the model has no such field. At mount, if the field breaks a rule above.
    #[must_use]
    pub fn lookup_field(mut self, field: &str) -> Self {
        let f = self.schema.field(field).unwrap_or_else(|| {
            panic!(
                "ViewSet `{}`: lookup_field(\"{field}\"): the model has no such field",
                self.schema.table
            )
        });
        self.item.lookup = Some(f);
        self
    }

    /// Let `PUT` on a missing row create it, at the key the URL names. A
    /// caller needs the create codename to create, the update one to replace.
    ///
    /// The key must be one the client picks: a [`Self::lookup_field`], or a
    /// primary key the database does not number. If two requests create the
    /// same key at once, one creates it and the other replaces it.
    ///
    /// A caller who may create learns whether a key is taken, also by a row
    /// it cannot see: the create answers `404`, as would any unique field.
    ///
    /// # Panics
    /// At mount, if the key is numbered by the database, or create or
    /// update is not mounted.
    #[must_use]
    pub fn upsert_on_put(mut self) -> Self {
        self.item.upsert = true;
        self
    }

    /// Serve one row per caller at the prefix itself, such as `/api/me/settings`:
    /// `GET`, `PUT` and `PATCH`, with no list, `POST` or `DELETE`. Your filter
    /// backends pick the row, so it needs one. No row answers `404`.
    ///
    /// With [`Self::upsert_on_put`], `PUT` creates the missing row. A filter
    /// backend must then pin a unique field with
    /// [`ViewSetFilter::write_pins`](super::ViewSetFilter::write_pins), so two
    /// first requests cannot make two rows; without one, the create is a
    /// logged `500`. Two rows in the scope are a logged `500` too.
    ///
    /// # Panics
    /// At mount, with no filter backend, or with a [`Self::lookup_field`].
    #[must_use]
    pub fn singleton(mut self) -> Self {
        self.item.singleton = true;
        self
    }

    /// The field the item route's capture names.
    pub(super) fn key_field(&self) -> Option<&'static FieldSchema> {
        self.item.lookup.or_else(|| self.schema.primary_key())
    }

    pub(super) fn assert_item_key_fits(&self) {
        let table = self.schema.table;
        if let Some(f) = self.item.lookup {
            let name = f.name;
            assert!(
                !self.item.singleton,
                "ViewSet `{table}`: a singleton has no key in its URL; drop lookup_field(\"{name}\")"
            );
            assert!(
                f.relation.is_none()
                    && matches!(
                        f.ty,
                        FieldType::I16
                            | FieldType::I32
                            | FieldType::I64
                            | FieldType::String
                            | FieldType::Uuid
                    ),
                "ViewSet `{table}`: lookup_field(\"{name}\") must be an integer, text or UUID field"
            );
            assert!(
                (f.unique || f.primary_key) && !f.nullable,
                "ViewSet `{table}`: lookup_field(\"{name}\") must be unique and not null, \
                 or one URL could name two rows; add #[rustango(unique)]"
            );
            crate::core::table_policy::assert_no_credentials(self.schema, "ViewSet", [name]);
            let shown = match self.serializers.retrieve() {
                None => self.fields.iter().any(|n| n == name),
                Some(_) => self.rendered_key(name).is_some(),
            };
            assert!(
                shown,
                "ViewSet `{table}`: lookup_field(\"{name}\") must be in the fields the answers \
                 show, so a client can build the URL"
            );
        }
        if self.item.singleton {
            assert!(
                !self.filter_backends.is_empty(),
                "ViewSet `{table}`: singleton() needs a filter backend that picks the caller's \
                 row; add one with .filter_backend(..)"
            );
        }
        if self.item.upsert {
            assert!(
                self.mounts(WriteAction::Create) && self.mounts(WriteAction::Update),
                "ViewSet `{table}`: upsert_on_put() creates and replaces; mount both"
            );
            let numbered = self.key_field().is_some_and(|f| f.auto);
            assert!(
                self.item.singleton || !numbered,
                "ViewSet `{table}`: upsert_on_put() needs a key the client picks, not one the \
                 database numbers; set a lookup_field(..)"
            );
        }
    }
}

/// What a key lookup found.
pub(super) enum Found {
    /// The row's primary key.
    Row(SqlValue),
    /// No row; the key the URL named, `None` for a singleton.
    Missing(Option<SqlValue>),
}

/// The primary key of the row `raw` names, else a `400` or `404`.
pub(super) async fn item_pk(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    parts: &Parts,
    raw: Option<&str>,
) -> Result<SqlValue, Response> {
    match find(state, acq, parts, raw, false).await? {
        Found::Row(pk) => Ok(pk),
        Found::Missing(_) => Err(json_error(StatusCode::NOT_FOUND, "not found")),
    }
}

/// Find the row `raw` names, unscoped: a hidden row is a `404` later.
/// With `probe` off, a primary key is trusted without a read.
pub(super) async fn find(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    parts: &Parts,
    raw: Option<&str>,
    probe: bool,
) -> Result<Found, Response> {
    let pk_field = pk_field_or_500(state)?;
    if state.vs.item.singleton {
        return only_row(state, acq, parts, pk_field).await;
    }
    let raw = raw.ok_or_else(|| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "an item route without a key",
        )
    })?;
    let field = state.vs.item.lookup().unwrap_or(pk_field);
    let key = crate::forms::parse_pk_string(field, raw)
        .map_err(|e| json_error(StatusCode::BAD_REQUEST, &e.to_string()))?;
    if field.primary_key {
        let pk = parse_pk_or_400(state, acq, pk_field, raw).await?;
        if !probe {
            return Ok(Found::Row(pk));
        }
        return Ok(
            match pk_where(acq, state, (pk_field, Op::Eq, pk.clone())).await? {
                Some(_) => Found::Row(pk),
                None => Found::Missing(Some(key)),
            },
        );
    }
    // The form the row stores it in: a SQLite UUID may be text.
    let stored = crate::sql::stored_key(&acq.pool, state.vs.schema, field, key.clone(), raw)
        .await
        .map_err(|e| json_server_error("viewset::lookup", &e))?
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "not found"))?;
    let op = if ignores_case(field) {
        Op::Eq
    } else {
        Op::ExactEq
    };
    match pk_where(acq, state, (field, op, stored)).await? {
        Some(pk) => parse_pk_or_400(state, acq, pk_field, &pk)
            .await
            .map(Found::Row),
        None if probe => Ok(Found::Missing(Some(key))),
        None => Err(json_error(StatusCode::NOT_FOUND, "not found")),
    }
}

/// Whether a key of `field` matches in any case. Every other key is compared
/// exactly, whatever the collation, as other backends compare.
pub(super) fn ignores_case(field: &FieldSchema) -> bool {
    field.case_insensitive && field.ty == FieldType::String
}

/// The primary key, as text, of the row where `field op value`.
async fn pk_where(
    acq: &mut AcquiredConn,
    state: &ViewSetState,
    (field, op, value): (&'static FieldSchema, Op, SqlValue),
) -> Result<Option<String>, Response> {
    let pk_field = pk_field_or_500(state)?;
    let mut q = SelectQuery::new(state.vs.schema);
    q.where_clause = WhereExpr::Predicate(Filter::new(field.column, op, value));
    q.limit = Some(1);
    let row = acq
        .select_one_as_json(&q, &[pk_field])
        .await
        .map_err(|e| json_server_error("viewset::lookup", &e))?;
    Ok(row.as_ref().and_then(|r| key_text(r.get(pk_field.name)?)))
}

/// The one row the request's scope leaves; two are a setup error.
async fn only_row(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    parts: &Parts,
    pk_field: &'static FieldSchema,
) -> Result<Found, Response> {
    let scope = scope_filters(state, parts, &HashMap::new());
    let mut q = SelectQuery::new(state.vs.schema);
    q.where_clause = narrow(q.where_clause, scope);
    q.limit = Some(2);
    let rows = acq
        .select_rows_as_json(&q, &[pk_field])
        .await
        .map_err(|e| json_server_error("viewset::singleton", &e))?;
    match rows.as_slice() {
        [] => Ok(Found::Missing(None)),
        [row] => {
            let pk = row
                .get(pk_field.name)
                .and_then(key_text)
                .unwrap_or_default();
            parse_pk_or_400(state, acq, pk_field, &pk)
                .await
                .map(Found::Row)
        }
        _ => Err(json_server_error(
            "viewset::singleton",
            &format!(
                "`{}`: two rows match a singleton's scope; its filter backends must leave one",
                state.vs.schema.table
            ),
        )),
    }
}

/// A key as the URL spells it.
pub(super) fn key_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A parsed key as a body member.
pub(super) fn key_json(v: &SqlValue) -> Value {
    match v {
        SqlValue::I16(n) => Value::from(*n),
        SqlValue::I32(n) => Value::from(*n),
        SqlValue::I64(n) => Value::from(*n),
        SqlValue::Uuid(u) => Value::String(u.hyphenated().to_string()),
        other => Value::String(other.to_display_string()),
    }
}

/// The `Location` key of a created row: the lookup field's value, else the
/// primary key.
pub(super) async fn location_key(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    (pk_field, pk): (&'static FieldSchema, &SqlValue),
    shown: &Value,
) -> String {
    let Some(field) = state.vs.item.lookup() else {
        return pk.to_display_string();
    };
    let rendered = state.vs.rendered_key(field.name).unwrap_or(field.name);
    if let Some(key) = shown.get(rendered).and_then(key_text) {
        return key;
    }
    // Not in the answer: read it.
    let q = SelectQuery::by_pk(state.vs.schema, pk_field.column, pk.clone());
    match acq.select_one_as_json(&q, &[field]).await {
        Ok(Some(row)) => row.get(field.name).and_then(key_text),
        _ => None,
    }
    .unwrap_or_else(|| pk.to_display_string())
}
