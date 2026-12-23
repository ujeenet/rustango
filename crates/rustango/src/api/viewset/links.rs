//! `#[serializer(many(writable))]`: the related keys a body holds, written
//! with its row, and the ones an answer shows.

use std::collections::{HashMap, HashSet};

use axum::http::request::Parts;
use axum::response::Response;
use serde_json::{json, Map, Value};

use super::write_hooks::Failed;
use super::{json_form_errors_msg, Bridged, ViewSet, ViewSetState, WriteSet};
use crate::auth::object_permissions::Hooks;
use crate::core::table_policy::{assert_generic, table_access};
#[cfg(feature = "serializer")]
use crate::core::SelectQuery;
use crate::core::{FieldSchema, FieldType, ModelEntry, ModelSchema, SqlValue, TableAccess};
use crate::fk_target::TargetRows;
use crate::forms::FormErrors;
use crate::sql::m2m::{junction_column_type, LinkField, LinkSide, SetDiff};
use crate::sql::{AfterCommit, ExecError, Pool, PoolTx};

/// Most keys one body may send for one relation.
const MAX_KEYS: usize = 1000;

/// A `many(writable)` field, checked at mount.
#[derive(Clone, Copy)]
pub(super) struct MountedLink {
    field: LinkField,
    side: LinkSide,
    target: &'static ModelSchema,
    on: &'static FieldSchema,
}

impl ViewSet {
    /// The `many(writable)` fields of a serializer.
    ///
    /// # Panics
    /// On a relation the model does not have, a table no generic view may
    /// serve, or a link table with a column nothing would fill.
    pub(super) fn mounted_links(&self, bridge: Option<&Bridged>) -> Vec<MountedLink> {
        bridge.map_or_else(Vec::new, |b| {
            b.link_fields()
                .iter()
                .map(|f| self.mount_link(*f))
                .collect()
        })
    }

    fn mount_link(&self, field: LinkField) -> MountedLink {
        let refuse = |why: String| -> ! {
            panic!(
                "ViewSet `{}`: many(writable) field `{}`: {why}",
                self.schema.table, field.key
            )
        };
        let Some(rel) = self.schema.m2m.iter().find(|r| r.name == field.relation) else {
            refuse(format!(
                "the model has no m2m relation `{}`; name one with `source`",
                field.relation
            ))
        };
        let Some(target) = ModelEntry::for_table(rel.to).map(|e| e.schema) else {
            refuse(format!("no model is registered for `{}`", rel.to))
        };
        assert_generic(target, "ViewSet many(writable)");
        if table_access(rel.through).is_some_and(|a| a != TableAccess::Open) {
            refuse(format!(
                "`{}` holds grants or credentials, which no generic view may write",
                rel.through
            ));
        }
        let (Some(on), Some(_)) = (target.primary_key(), self.schema.primary_key()) else {
            refuse("both models need a primary key".to_owned())
        };
        if field.ty != on.ty && field.ty != junction_column_type(on.ty) {
            refuse(format!(
                "its keys are {:?}, but the key of `{}` is {:?}",
                field.ty, target.table, on.ty
            ));
        }
        let through = ModelEntry::for_table(rel.through).map(|e| e.schema);
        if through.is_none() && !rel.auto_create {
            refuse(format!("no model is registered for `{}`", rel.through));
        }
        if let Some(through) = through {
            // The m2m manager's rule: a hidden link row would still block or count.
            if !crate::core::m2m_through::visible(through) {
                refuse(format!(
                    "`{}` has a soft delete or global scopes; a link table may have neither, \
                     as with `through = Model`",
                    through.name
                ));
            }
            for col in [rel.src_col, rel.dst_col] {
                if through.field_by_column(col).is_none() {
                    refuse(format!("`{}` has no column `{col}`", through.name));
                }
            }
            let unfilled: Vec<_> = through
                .scalar_fields()
                .filter(|f| f.column != rel.src_col && f.column != rel.dst_col)
                .filter(|f| {
                    !(f.nullable
                        || f.auto
                        || f.default.is_some()
                        || f.generated_as.is_some()
                        || f.is_auto_timestamp()
                        || f.is_rust_side_uuid())
                })
                .map(|f| f.name)
                .collect();
            if !unfilled.is_empty() {
                refuse(format!(
                    "`{}` needs {unfilled:?}, which a list of keys cannot give; \
                     make them nullable or give them a default, or serve `{}` by its own ViewSet",
                    through.name, through.name
                ));
            }
        }
        MountedLink {
            field,
            side: LinkSide::of(rel),
            target,
            on,
        }
    }
}

impl MountedLink {
    /// The target rows this request sees.
    fn seen(&self, parts: &Parts, hooks: Hooks) -> TargetRows {
        TargetRows {
            model: self.target,
            on: self.on,
            scope: hooks.row_scope(self.target, parts),
            gated: hooks.any(self.target.table, "view"),
        }
    }
}

/// The body's keys for one relation, each once.
pub(super) struct SentLinks {
    /// Its place in [`WriteSet::links`].
    at: usize,
    pub(super) relation: &'static str,
    pub(super) keys: Vec<SqlValue>,
}

/// One `many(writable)` field, for one write request.
pub(super) struct LinkWrite {
    link: MountedLink,
    seen: TargetRows,
    /// With a `related_filter`: the rows a new link may name.
    linkable: Option<TargetRows>,
}

/// What one update does to the links of one relation.
pub(super) struct LinkChange {
    at: usize,
    keys: Vec<SqlValue>,
    diff: SetDiff,
}

impl LinkWrite {
    pub(super) fn for_request(state: &ViewSetState, parts: &Parts, link: &MountedLink) -> Self {
        let seen = link.seen(parts, state.vs.hooks);
        let no_params = HashMap::new();
        let extra: Vec<_> = state
            .vs
            .related_filters
            .iter()
            .filter(|(name, _)| name == link.field.relation)
            .flat_map(|(_, backend)| backend.filter_with(parts, &no_params, link.target))
            .collect();
        let linkable = (!extra.is_empty()).then(|| {
            let mut rows = seen.clone();
            rows.scope.extend(extra);
            rows
        });
        Self {
            link: *link,
            seen,
            linkable,
        }
    }

    pub(super) fn key(&self) -> &'static str {
        self.link.field.key
    }
}

/// `value` as a key of type `ty`; `None` when it is not one.
fn key_of(value: &Value, ty: FieldType) -> Option<SqlValue> {
    match ty {
        FieldType::String => value.as_str().map(|s| SqlValue::String(s.to_owned())),
        FieldType::Uuid => value
            .as_str()
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .map(SqlValue::Uuid),
        _ => value.as_i64().map(SqlValue::I64),
    }
}

fn keys_of(value: &Value, ty: FieldType) -> Result<Vec<SqlValue>, String> {
    let Some(sent) = value.as_array() else {
        return Err("expected a list of keys".to_owned());
    };
    let mut once = HashSet::new();
    let mut keys = Vec::new();
    for v in sent {
        let Some(key) = key_of(v, ty) else {
            return Err(format!("`{v}` is not a key"));
        };
        if once.insert(key.to_display_string()) {
            keys.push(key);
        }
    }
    if keys.len() > MAX_KEYS {
        return Err(format!("at most {MAX_KEYS} keys"));
    }
    Ok(keys)
}

/// Missing and hidden targets answer the same.
fn no_such(errs: &mut FormErrors, key: &'static str, refused: &[&SqlValue]) {
    let list: Vec<_> = refused.iter().map(|k| k.to_display_string()).collect();
    errs.add(key, format!("no such object: {}", list.join(", ")));
}

impl WriteSet {
    /// The links `json` sends; a `422` for a list that holds no keys.
    pub(super) fn sent_links(
        &self,
        json: &Value,
        entry: Option<usize>,
    ) -> Result<Vec<SentLinks>, Response> {
        let mut errs = FormErrors::default();
        let mut sent = Vec::new();
        for (at, w) in self.links.iter().enumerate() {
            let Some(value) = json.get(w.key()) else {
                continue;
            };
            match keys_of(value, w.link.field.ty) {
                Ok(keys) => sent.push(SentLinks {
                    at,
                    relation: w.link.field.relation,
                    keys,
                }),
                Err(msg) => errs.add(w.key(), msg),
            }
        }
        refuse_links(&errs, entry)?;
        Ok(sent)
    }

    /// The keys among `asked` that `rows` holds for this request.
    async fn admitted(
        &self,
        pool: &Pool,
        tx: &mut PoolTx<'_>,
        rows: &TargetRows,
        asked: Vec<SqlValue>,
    ) -> Result<HashSet<String>, ExecError> {
        let (parts, hooks) = &self.view_gate;
        rows.admitted(pool, Some(tx), asked, |row| {
            hooks.allows(rows.model.table, "view", parts, Some(row))
        })
        .await
    }

    /// Refuse new rows that link a target the caller may not: one read per
    /// relation for the whole batch.
    pub(super) async fn check_new_links(
        &self,
        pool: &Pool,
        tx: &mut PoolTx<'_>,
        rows: &[&[SentLinks]],
        bulk: bool,
    ) -> Result<(), Failed> {
        for (at, w) in self.links.iter().enumerate() {
            let of =
                |row: &'_ &[SentLinks]| row.iter().find(|s| s.at == at).map(|s| s.keys.clone());
            let asked: Vec<SqlValue> = rows.iter().filter_map(of).flatten().collect();
            if asked.is_empty() {
                continue;
            }
            let may = w.linkable.as_ref().unwrap_or(&w.seen);
            let may = self
                .admitted(pool, tx, may, asked)
                .await
                .map_err(|e| Failed::query("viewset::create::links", &e))?;
            for (i, row) in rows.iter().enumerate() {
                let Some(sent) = row.iter().find(|s| s.at == at) else {
                    continue;
                };
                let refused: Vec<_> = (sent.keys.iter())
                    .filter(|k| !may.contains(&k.to_display_string()))
                    .collect();
                if !refused.is_empty() {
                    let mut errs = FormErrors::default();
                    no_such(&mut errs, w.key(), &refused);
                    refuse_links(&errs, bulk.then_some(i))?;
                }
            }
        }
        Ok(())
    }

    /// Link the new rows `pks`: one bulk insert per relation.
    pub(super) async fn insert_links(
        &self,
        (tx, after): (&mut PoolTx<'_>, &mut Vec<AfterCommit>),
        rows: &[&[SentLinks]],
        pks: &[SqlValue],
    ) -> Result<(), ExecError> {
        for (at, w) in self.links.iter().enumerate() {
            let new: Vec<(SqlValue, Vec<SqlValue>)> = rows
                .iter()
                .zip(pks)
                .filter_map(|(row, pk)| {
                    let sent = row.iter().find(|s| s.at == at)?;
                    (!sent.keys.is_empty()).then(|| (pk.clone(), sent.keys.clone()))
                })
                .collect();
            if new.is_empty() {
                continue;
            }
            w.link.side.insert_new(tx, &new).await?;
            for (pk, keys) in new {
                let diff = SetDiff::between(Vec::new(), &keys);
                after.extend(w.link.side.changed(pk, keys, diff));
            }
        }
        Ok(())
    }

    /// What `sent` changes on the row `pk`, whose lock `tx` holds. Links the
    /// caller cannot see stay, and count as missing when sent.
    pub(super) async fn link_changes(
        &self,
        pool: &Pool,
        tx: &mut PoolTx<'_>,
        pk: &SqlValue,
        sent: &[SentLinks],
    ) -> Result<Vec<LinkChange>, Failed> {
        let failed = |e: ExecError| Failed::query("viewset::update::links", &e);
        let mut changes = Vec::with_capacity(sent.len());
        let mut errs = FormErrors::default();
        for s in sent {
            let w = &self.links[s.at];
            let stored = w.link.side.stored(tx, pk).await.map_err(failed)?;
            let was: HashSet<String> = stored.iter().map(SqlValue::to_display_string).collect();
            let is_new = |k: &&SqlValue| !was.contains(&k.to_display_string());
            let mut asked: Vec<SqlValue> = s.keys.iter().filter(is_new).cloned().collect();
            let new = asked.clone();
            // Nothing hides a target: every stored link is one the caller saw.
            let narrowed = w.seen.narrows();
            if narrowed {
                asked.extend(stored.iter().cloned());
            }
            let seen = self
                .admitted(pool, tx, &w.seen, asked)
                .await
                .map_err(failed)?;
            let may = match &w.linkable {
                Some(rows) => self.admitted(pool, tx, rows, new).await.map_err(failed)?,
                None => seen.clone(),
            };
            let sees = |k: &SqlValue| !narrowed || seen.contains(&k.to_display_string());
            let refused: Vec<_> = (s.keys.iter())
                .filter(|k| match is_new(k) {
                    true => !may.contains(&k.to_display_string()),
                    false => !sees(k),
                })
                .collect();
            if !refused.is_empty() {
                no_such(&mut errs, w.key(), &refused);
                continue;
            }
            let mut keys = s.keys.clone();
            keys.extend(stored.iter().filter(|k| !sees(k)).cloned());
            let diff = SetDiff::between(stored, &keys);
            changes.push(LinkChange {
                at: s.at,
                keys,
                diff,
            });
        }
        refuse_links(&errs, None)?;
        Ok(changes)
    }

    /// Store `changes` on the row `pk`.
    pub(super) async fn apply_links(
        &self,
        (tx, after): (&mut PoolTx<'_>, &mut Vec<AfterCommit>),
        pk: &SqlValue,
        changes: Vec<LinkChange>,
    ) -> Result<(), ExecError> {
        for c in changes.into_iter().filter(|c| !c.diff.is_empty()) {
            let side = &self.links[c.at].link.side;
            side.apply(tx, pk, &c.diff).await?;
            after.extend(side.changed(pk.clone(), c.keys, c.diff));
        }
        Ok(())
    }

    /// `changes` for the row's audit entry.
    pub(super) fn audited_links(&self, changes: &[LinkChange]) -> Map<String, Value> {
        changes
            .iter()
            .filter(|c| !c.diff.is_empty())
            .map(|c| {
                let relation = self.links[c.at].link.field.relation;
                (relation.to_owned(), audited(&c.diff.added, &c.diff.removed))
            })
            .collect()
    }
}

/// The links of a new row, for its audit entry.
pub(super) fn audited_new(sent: &[SentLinks]) -> Map<String, Value> {
    sent.iter()
        .filter(|s| !s.keys.is_empty())
        .map(|s| (s.relation.to_owned(), audited(&s.keys, &[])))
        .collect()
}

fn audited(added: &[SqlValue], removed: &[SqlValue]) -> Value {
    let list = |keys: &[SqlValue]| -> Vec<Value> {
        keys.iter().filter_map(|k| k.clone().into_json()).collect()
    };
    json!({ "added": list(added), "removed": list(removed) })
}

fn refuse_links(errs: &FormErrors, entry: Option<usize>) -> Result<(), Response> {
    if errs.is_empty() {
        return Ok(());
    }
    let msg = super::write_hooks::prefixed(entry, "invalid input");
    Err(json_form_errors_msg(&msg, errs))
}

/// One shown `many(writable)` field, for one request.
#[cfg(feature = "serializer")]
pub(super) struct LinkRead {
    link: MountedLink,
    seen: TargetRows,
    hooks: Hooks,
    /// The request, kept only when a "view" hook judges the targets.
    parts: Option<Parts>,
}

#[cfg(feature = "serializer")]
impl LinkRead {
    pub(super) fn for_request(link: &MountedLink, parts: &Parts, hooks: Hooks) -> Option<Self> {
        link.field.shown.then(|| {
            let seen = link.seen(parts, hooks);
            Self {
                link: *link,
                hooks,
                parts: seen.gated.then(|| parts.clone()),
                seen,
            }
        })
    }

    pub(super) fn field(&self) -> &LinkField {
        &self.link.field
    }

    /// The keys each row of `owners` links and the caller sees, sorted, by
    /// the owner's key text: one read of the links, one of hidden targets.
    pub(super) async fn load(
        &self,
        pool: &Pool,
        owners: Vec<SqlValue>,
    ) -> Result<HashMap<String, Vec<Value>>, ExecError> {
        let mut links = self.link.linked(pool, owners).await?;
        if self.seen.narrows() {
            let asked = links.iter().map(|(_, k)| k.clone()).collect();
            let table = self.seen.model.table;
            let sees = |row: &Value| {
                let parts = self.parts.as_ref();
                parts.is_some_and(|p| self.hooks.allows(table, "view", p, Some(row)))
            };
            let seen = self.seen.admitted(pool, None, asked, sees).await?;
            links.retain(|(_, k)| seen.contains(&k.to_display_string()));
        }
        links.sort_by(|(_, a), (_, b)| match (a, b) {
            (SqlValue::I64(a), SqlValue::I64(b)) => a.cmp(b),
            _ => a.to_display_string().cmp(&b.to_display_string()),
        });
        let mut out: HashMap<String, Vec<Value>> = HashMap::new();
        for (owner, key) in links {
            let keys = out.entry(owner).or_default();
            // A keyless link table can hold one link twice.
            if let Some(key) = key.into_json().filter(|k| keys.last() != Some(k)) {
                keys.push(key);
            }
        }
        Ok(out)
    }
}

#[cfg(feature = "serializer")]
impl MountedLink {
    /// `(owner key text, target key)` of every link of `owners`.
    async fn linked(
        &self,
        pool: &Pool,
        owners: Vec<SqlValue>,
    ) -> Result<Vec<(String, SqlValue)>, ExecError> {
        let LinkSide {
            junction,
            src_col,
            dst_col,
            ..
        } = self.side;
        let ends = [src_col, dst_col].map(|c| junction.field_by_column(c));
        let ([Some(src), Some(dst)], false) = (ends, owners.is_empty()) else {
            return Ok(Vec::new());
        };
        let base = SelectQuery::new(junction);
        let mut out = Vec::new();
        for batch in crate::sql::select_key_batches(pool.dialect(), &base, false, owners)? {
            let q = SelectQuery::by_pk_in(junction, src_col, batch);
            for row in crate::sql::select_rows_as_json(&q, &[src, dst], pool).await? {
                let key = key_of(&row[dst.name], junction_column_type(self.on.ty));
                if let Some(key) = key {
                    out.push((crate::fk_target::key_text(&row, src), key));
                }
            }
        }
        Ok(out)
    }
}
