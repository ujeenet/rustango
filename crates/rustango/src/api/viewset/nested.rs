//! A ViewSet under one row of another model, `/posts/{post_id}/comments`:
//! the parent is checked before any child query runs.

#[cfg(feature = "openapi")]
use crate::api::openapi::Parameter;
use std::collections::HashMap;
use std::sync::Arc;

use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};

use super::{json_error, json_server_error, match_nothing, perm_refusal, AcquiredConn};
use super::{PermOutcome, ViewSet, ViewSetFilter, ViewSetState, WritePin};
use crate::auth::access::Need;
use crate::core::{Filter, ModelSchema, Op, Relation, SelectQuery, SqlValue, WhereExpr};
use crate::fk_target::narrow;

/// Who sees a parent row: the parent's own filter, or nobody said otherwise.
#[derive(Clone)]
enum ParentFilter {
    Filtered(Arc<dyn ViewSetFilter>),
    Unfiltered,
}

/// The parent of a nested ViewSet. Set it with [`ViewSet::nested_under`].
///
/// A parent's own filters, such as an `OwnedBy`, live on its ViewSet, not on
/// the model. So say who sees a parent: [`Self::parent_filter`], or
/// [`Self::parent_unfiltered`] when its scopes and hooks are enough.
#[derive(Clone)]
#[must_use]
pub struct Nested {
    parent: &'static ModelSchema,
    field: String,
    who: Option<ParentFilter>,
    perms: Option<Vec<String>>,
    /// The prefix's capture that names the parent, set at mount.
    capture: String,
}

impl Nested {
    /// Children of `parent` whose foreign key `field` points at it.
    pub fn new(parent: &'static ModelSchema, field: &str) -> Self {
        Self {
            parent,
            field: field.to_owned(),
            who: None,
            perms: None,
            capture: String::new(),
        }
    }

    /// The parent rows a caller reaches, as on the parent's own ViewSet.
    pub fn parent_filter(mut self, backend: impl ViewSetFilter) -> Self {
        self.who = Some(ParentFilter::Filtered(Arc::new(backend)));
        self
    }

    /// Every parent row its scopes and "view" hook leave is reachable.
    pub fn parent_unfiltered(mut self) -> Self {
        self.who = Some(ParentFilter::Unfiltered);
        self
    }

    /// Codenames a caller needs on the parent. By default its `view` codename
    /// when the child names any codenames, else none.
    pub fn parent_perms<I, S>(mut self, codenames: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.perms = Some(codenames.into_iter().map(Into::into).collect());
        self
    }
}

/// The parent's key, as the request named it; put there by [`admit_parent`].
#[derive(Clone)]
struct ParentKey(SqlValue);

/// The child rows under the request's parent, and the pin of new ones.
struct UnderParent {
    field: &'static crate::core::FieldSchema,
}

impl UnderParent {
    fn key(parts: &Parts) -> Option<&SqlValue> {
        parts.extensions.get::<ParentKey>().map(|k| &k.0)
    }
}

impl ViewSetFilter for UnderParent {
    fn filter(&self, _: &HashMap<String, String>, schema: &'static ModelSchema) -> Vec<WhereExpr> {
        vec![match_nothing(schema)]
    }

    fn filter_with(
        &self,
        parts: &Parts,
        _: &HashMap<String, String>,
        schema: &'static ModelSchema,
    ) -> Vec<WhereExpr> {
        match Self::key(parts) {
            Some(key) => vec![WhereExpr::Predicate(Filter::new(
                self.field.column,
                Op::Eq,
                key.clone(),
            ))],
            None => vec![match_nothing(schema)],
        }
    }

    fn write_pins(&self, parts: &Parts, _: &'static ModelSchema) -> Vec<WritePin> {
        match Self::key(parts) {
            Some(key) => vec![WritePin::field(self.field.name, key.clone())],
            None => vec![WritePin::Deny],
        }
    }
}

impl ViewSet {
    /// Serve this model's rows under one row of a parent model, one level
    /// deep. The prefix names the parent: `.router("/posts/{post_id}/comments", pool)`.
    ///
    /// Every route, actions and bulk delete included, first checks the
    /// codenames of child and parent, then the parent row: a missing or
    /// hidden parent is a `404` and no child query runs. The foreign key is
    /// pinned to the parent, so a body cannot move a child elsewhere.
    ///
    /// # Panics
    /// At mount: when neither `parent_filter` nor `parent_unfiltered` was
    /// called, the prefix has no capture or more than one, or `field` is not
    /// a foreign key to the parent's primary key.
    #[must_use]
    pub fn nested_under(mut self, nested: Nested) -> Self {
        self.nested = Some(nested);
        self
    }

    /// Bind the parent to the prefix's capture and add the child filter.
    pub(super) fn mount_nested(&mut self, prefix: &str) {
        let table = self.schema.table;
        let child_codenames = self.has_codenames();
        let pk_param = self.pk_param.clone();
        let Some(n) = &mut self.nested else {
            return;
        };
        let parent = n.parent.table;
        let at = format!("ViewSet `{table}`: nested_under(`{parent}`)");
        assert!(
            n.who.is_some(),
            "{at}: say who sees a parent with .parent_filter(..), or .parent_unfiltered() \
             when its scopes and hooks are enough"
        );
        let captures: Vec<&str> = prefix
            .split('/')
            .filter_map(|seg| seg.strip_prefix('{')?.strip_suffix('}'))
            .collect();
        let [capture] = captures[..] else {
            panic!(
                "{at}: the prefix names the parent in one capture, such as \
                 \"/posts/{{post_id}}/comments\"; got \"{prefix}\""
            )
        };
        assert!(
            capture != pk_param && !capture.starts_with('*'),
            "{at}: the parent capture `{capture}` must differ from the item's `{pk_param}`"
        );
        n.capture = capture.to_owned();
        let parent_pk = n
            .parent
            .primary_key()
            .unwrap_or_else(|| panic!("{at}: the parent has no primary key"));
        let field = self.schema.field(&n.field).filter(|f| {
            matches!(
                f.relation,
                Some(Relation::Fk { to, on } | Relation::O2O { to, on })
                    if to == parent && on == parent_pk.column
            )
        });
        let field = field.unwrap_or_else(|| {
            panic!(
                "{at}: `{}` must be a foreign key to `{parent}.{}`",
                n.field, parent_pk.column
            )
        });
        if n.perms.is_none() {
            n.perms = Some(if child_codenames {
                vec![format!("{parent}.view")]
            } else {
                Vec::new()
            });
        }
        self.filter_backends.push(Arc::new(UnderParent { field }));
    }

    /// Whether any route of this ViewSet names codenames.
    fn has_codenames(&self) -> bool {
        let p = &self.perms;
        [
            &p.list,
            &p.retrieve,
            &p.create,
            &p.update,
            &p.destroy,
            &p.list_any,
            &p.retrieve_any,
            &p.create_any,
            &p.update_any,
            &p.destroy_any,
        ]
        .iter()
        .any(|v| !v.is_empty())
            || self
                .actions
                .iter()
                .any(|a| a.needs(self).0.all.len() + a.needs(self).0.any.len() > 0)
    }

    /// Whether every write gets `field` from the server: the parent's key, or
    /// a filter backend's pin.
    #[cfg(feature = "openapi")]
    pub(super) fn is_pinned(&self, field: &str) -> bool {
        let parent = self
            .nested
            .as_ref()
            .and_then(|n| self.schema.field(&n.field));
        parent.is_some_and(|f| f.name == field)
            || self
                .filter_backends
                .iter()
                .any(|b| b.pinned_fields().contains(&field))
    }

    /// The parent's path parameter, for the OpenAPI document.
    #[cfg(feature = "openapi")]
    pub(super) fn parent_param(&self, prefix: &str) -> Option<Parameter> {
        let n = self.nested.as_ref()?;
        let capture = prefix
            .split('/')
            .find_map(|seg| seg.strip_prefix('{')?.strip_suffix('}'))?;
        let pk = n.parent.primary_key()?;
        let schema = super::openapi::field_type_to_schema(pk.ty);
        Some(
            Parameter::path(capture, schema)
                .description(format!("Primary key of the parent ({})", n.parent.table)),
        )
    }

    /// What [`admit_parent`] answers before any route, where the route does
    /// not document that status itself.
    #[cfg(feature = "openapi")]
    pub(super) fn document_parent_check(&self, item: &mut crate::api::openapi::PathItem) {
        use crate::api::openapi::Response;
        let Some(n) = &self.nested else {
            return;
        };
        let mut answers = vec![("404", "the parent is missing or hidden")];
        if n.parent
            .primary_key()
            .is_some_and(|f| f.ty != crate::core::FieldType::String)
        {
            answers.push(("400", "malformed parent key"));
        }
        // Unset means the parent's `view` codename when the child has any.
        if n.perms
            .as_ref()
            .map_or_else(|| self.has_codenames(), |p| !p.is_empty())
        {
            #[cfg(feature = "tenancy")]
            answers.push(("401", "authentication required"));
            answers.push(("403", "permission denied"));
        }
        let ops = [
            &mut item.get,
            &mut item.post,
            &mut item.put,
            &mut item.patch,
            &mut item.delete,
            &mut item.query,
        ];
        for op in ops.into_iter().flatten() {
            for (code, text) in &answers {
                op.responses
                    .entry((*code).to_owned())
                    .or_insert_with(|| Response::new(*text));
            }
        }
    }
}

/// Check the parent the URL names: its codenames, then the row, read once.
/// Missing or hidden is a `404`.
pub(super) async fn admit_parent(
    state: &ViewSetState,
    parts: &mut Parts,
    acq: &mut AcquiredConn,
) -> Result<(), Response> {
    let Some(n) = &state.vs.nested else {
        return Ok(());
    };
    let perms = n.perms.as_deref().unwrap_or_default();
    let need = Need {
        all: perms,
        any: &[],
    };
    match state.check_perm(need, parts, acq).await {
        PermOutcome::Allow => {}
        refused => return Err(perm_refusal(refused, parts)),
    }
    let params =
        <axum::extract::RawPathParams as axum::extract::FromRequestParts<()>>::from_request_parts(
            parts,
            &(),
        )
        .await
        .map_err(axum::response::IntoResponse::into_response)?;
    let Some(raw) = params
        .iter()
        .find(|(name, _)| *name == n.capture)
        .map(|(_, v)| v.to_owned())
    else {
        return Err(json_server_error(
            "viewset::nested",
            &"the parent capture is missing",
        ));
    };
    let (parent, hooks) = (n.parent, state.vs.hooks);
    let pk = parent
        .primary_key()
        .ok_or_else(|| json_server_error("viewset::nested", &"the parent has no key"))?;
    let key = crate::forms::parse_pk_string(pk, &raw)
        .map_err(|e| json_error(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let key = crate::sql::stored_key(&acq.pool, parent, pk, key, &raw)
        .await
        .map_err(|e| json_server_error("viewset::nested", &e))?
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "not found"))?;
    let mut scope = hooks.row_scope(parent, parts);
    if let Some(ParentFilter::Filtered(backend)) = &n.who {
        scope.extend(backend.filter_with(parts, &HashMap::new(), parent));
    }
    let mut q = SelectQuery::by_pk(parent, pk.column, key.clone());
    q.where_clause = narrow(q.where_clause, scope);
    let hooked = hooks.any(parent.table, "view");
    let fields: Vec<_> = if hooked {
        parent.scalar_fields().collect()
    } else {
        vec![pk]
    };
    let row = acq
        .select_one_as_json(&q, &fields)
        .await
        .map_err(|e| json_server_error("viewset::nested", &e))?;
    match row {
        Some(row) if !hooked || hooks.allows(parent.table, "view", parts, Some(&row)) => {
            parts.extensions.insert(ParentKey(key));
            Ok(())
        }
        _ => Err(json_error(StatusCode::NOT_FOUND, "not found").into_response()),
    }
}
