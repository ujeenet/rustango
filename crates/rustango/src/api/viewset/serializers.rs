//! Which serializer each action reads a body with and renders a row with.

#[cfg(feature = "serializer")]
use crate::api::serializer::ModelSerializer;
#[cfg(feature = "serializer")]
use crate::sql::DecodeModel;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::links::MountedLink;
use super::{Prefetch, SerializerBridge, ViewSet, WriteAction};
use crate::core::joins::relation_path;
use crate::core::{Join, WriteKind};

pub(super) type Bridged = Arc<dyn SerializerBridge>;

/// Every `(model, column)` a serializer uses and the codenames it needs;
/// none when the column is open.
pub(crate) type Guarded = BTreeMap<(&'static str, String), BTreeSet<&'static str>>;

/// The serializer of each action; an unset one falls back to `all`.
#[derive(Clone, Default)]
pub(super) struct Serializers {
    pub(super) all: Option<Bridged>,
    pub(super) list: Option<Bridged>,
    pub(super) retrieve: Option<Bridged>,
    pub(super) create: Option<Bridged>,
    pub(super) update: Option<Bridged>,
}

impl Serializers {
    /// Renders list rows; ordering and cursors follow it.
    pub(super) fn list(&self) -> Option<&Bridged> {
        self.list.as_ref().or(self.all.as_ref())
    }

    /// Renders one row: the retrieve, and the answer to every write.
    pub(super) fn retrieve(&self) -> Option<&Bridged> {
        self.retrieve.as_ref().or(self.all.as_ref())
    }

    /// Reads the body of a create or an update.
    pub(super) fn write(&self, kind: WriteKind) -> Option<&Bridged> {
        match kind {
            WriteKind::Insert => self.create.as_ref(),
            WriteKind::Update => self.update.as_ref(),
        }
        .or(self.all.as_ref())
    }

    /// Every serializer set, the fallback included.
    pub(super) fn each(&self) -> impl Iterator<Item = &Bridged> {
        [
            &self.all,
            &self.list,
            &self.retrieve,
            &self.create,
            &self.update,
        ]
        .into_iter()
        .flatten()
    }

    /// Whether an action has a serializer of its own.
    pub(super) fn per_action(&self) -> bool {
        [&self.list, &self.retrieve, &self.create, &self.update]
            .into_iter()
            .any(Option::is_some)
    }
}

/// What rendering one shape loads next to its rows, worked out at mount.
#[derive(Clone, Default)]
pub(super) struct RenderPlan {
    pub(super) bridge: Option<Bridged>,
    pub(super) joins: Vec<Join>,
    /// Each prefetched relation and the table it reads.
    pub(super) prefetch: Vec<(Prefetch, &'static str)>,
    /// The `many(writable)` fields it shows.
    #[cfg_attr(not(feature = "serializer"), allow(dead_code))]
    pub(super) links: Vec<MountedLink>,
    /// The fields it shows only to holders of one of these codenames.
    #[cfg_attr(not(feature = "serializer"), allow(dead_code))]
    pub(super) hidden_unless: Vec<(String, Vec<&'static str>)>,
}

/// The two shapes a ViewSet answers with, and the links its writes store.
#[derive(Clone, Default)]
pub(super) struct RenderPlans {
    pub(super) list: RenderPlan,
    pub(super) item: RenderPlan,
    created: Vec<MountedLink>,
    updated: Vec<MountedLink>,
}

/// One of [`RenderPlans`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    List,
    Item,
}

impl RenderPlans {
    #[cfg_attr(not(feature = "serializer"), allow(dead_code))]
    pub(super) fn of(&self, shape: Shape) -> &RenderPlan {
        match shape {
            Shape::List => &self.list,
            Shape::Item => &self.item,
        }
    }

    /// The `many(writable)` fields of a write's body.
    pub(super) fn written(&self, kind: WriteKind) -> &[MountedLink] {
        match kind {
            WriteKind::Insert => &self.created,
            WriteKind::Update => &self.updated,
        }
    }
}

/// One serializer per action.
#[cfg(feature = "serializer")]
impl ViewSet {
    /// Render the rows of a list through `S`, such as a short form without
    /// the long columns. `?ordering=` and cursors follow it.
    ///
    /// [`Self::serializer`] stays the fallback of every action without its
    /// own. Without it, each mounted action needs one.
    ///
    /// # Panics
    /// At mount, when an action has none, or when a column has
    /// `requires_perm` in one serializer and not in another that uses it.
    #[must_use]
    pub fn list_serializer<S>(mut self) -> Self
    where
        S: ModelSerializer + Send + Sync + 'static,
        S::Model: DecodeModel,
    {
        self.serializers.list = Some(super::bridge::<S>());
        self
    }

    /// Render one row through `S`: the retrieve, and the answer to every
    /// write. See [`Self::list_serializer`].
    #[must_use]
    pub fn retrieve_serializer<S>(mut self) -> Self
    where
        S: ModelSerializer + Send + Sync + 'static,
        S::Model: DecodeModel,
    {
        self.serializers.retrieve = Some(super::bridge::<S>());
        self
    }

    /// Read and check the body of a create through `S`. The answer is
    /// rendered by [`Self::retrieve_serializer`]. See [`Self::list_serializer`].
    #[must_use]
    pub fn create_serializer<S>(mut self) -> Self
    where
        S: ModelSerializer + Send + Sync + 'static,
        S::Model: DecodeModel,
    {
        self.serializers.create = Some(super::bridge::<S>());
        self
    }

    /// Read and check the body of a PUT or PATCH through `S`. The answer is
    /// rendered by [`Self::retrieve_serializer`]. See [`Self::list_serializer`].
    #[must_use]
    pub fn update_serializer<S>(mut self) -> Self
    where
        S: ModelSerializer + Send + Sync + 'static,
        S::Model: DecodeModel,
    {
        self.serializers.update = Some(super::bridge::<S>());
        self
    }
}

impl ViewSet {
    /// With a serializer per action, every mounted action has one and they
    /// guard the same columns the same way.
    ///
    /// # Panics
    /// When they do not.
    pub(super) fn assert_serializers_agree(&self) {
        if !self.serializers.per_action() {
            return;
        }
        let table = self.schema.table;
        let mut roles: Vec<(&str, Option<&Bridged>, bool)> = vec![
            ("list", self.serializers.list(), true),
            ("retrieve", self.serializers.retrieve(), true),
        ];
        for (name, action, kind) in [
            ("create", WriteAction::Create, WriteKind::Insert),
            ("update", WriteAction::Update, WriteKind::Update),
        ] {
            if self.mounts(action) {
                roles.push((name, self.serializers.write(kind), false));
            }
        }
        let mut seen: BTreeMap<(&'static str, String), (&str, BTreeSet<&'static str>)> =
            BTreeMap::new();
        for (name, bridge, shown) in roles {
            let Some(bridge) = bridge else {
                panic!(
                    "ViewSet `{table}`: {name} has no serializer; add .{name}_serializer::<S>(), \
                     or .serializer::<S>() for every action without its own"
                );
            };
            for (key, needs) in bridge.guarded(shown) {
                let Some((first, guard)) = seen.get(&key) else {
                    seen.insert(key, (name, needs));
                    continue;
                };
                assert!(
                    *guard == needs,
                    "ViewSet `{table}`: `{}` of `{}` needs {guard:?} in the {first} serializer and \
                     {needs:?} in the {name} one; give it the same #[serializer(requires_perm)] \
                     in each serializer that shows or writes it",
                    key.1,
                    key.0
                );
            }
        }
    }

    /// What the two shapes load. Each loaded table must have no "view" hook:
    /// it judges rows one by one, which a join or prefetch skips. Scopes are
    /// fine: the loads apply them.
    ///
    /// # Panics
    /// On a relation that cannot load, or a loaded table with a "view" hook.
    pub(super) fn render_plans(&self) -> RenderPlans {
        let plans = RenderPlans {
            list: self.render_plan(self.serializers.list()),
            item: self.render_plan(self.serializers.retrieve()),
            created: self.mounted_links(self.serializers.write(WriteKind::Insert)),
            updated: self.mounted_links(self.serializers.write(WriteKind::Update)),
        };
        for p in &self.prefetch {
            let loaded = [&plans.list, &plans.item]
                .iter()
                .any(|plan| plan.prefetch.iter().any(|(q, _)| q.relation == p.relation));
            assert!(
                loaded,
                "ViewSet `{}`: prefetch_related(\"{}\"): the serializer has no `many` field over it",
                self.schema.table, p.relation
            );
        }
        plans
    }

    fn render_plan(&self, bridge: Option<&Bridged>) -> RenderPlan {
        let table = self.schema.table;
        let Some(bridge) = bridge else {
            assert!(
                self.related_joins.is_empty() && self.prefetch.is_empty(),
                "ViewSet `{table}`: select_related / prefetch_related fill serializer fields; \
                 call .serializer::<S>() too",
            );
            return RenderPlan::default();
        };
        // One serializer loads every join it was given, as it always did.
        let reads = bridge
            .joined_fields()
            .filter(|_| self.serializers.per_action());
        let joins: Vec<Join> = self
            .related_joins
            .iter()
            .filter(|j| {
                let path = relation_path(j.alias);
                let first = path.split("__").next().unwrap_or(path);
                reads.map_or(true, |fields| fields.contains(&first))
            })
            .cloned()
            .collect();
        let prefetch: Vec<(Prefetch, &'static str)> = self
            .prefetch
            .iter()
            .filter_map(|p| {
                let found = bridge.prefetch_table(&p.relation, p.children.as_deref())?;
                let child = found.unwrap_or_else(|e| {
                    panic!(
                        "ViewSet `{table}`: prefetch_related(\"{}\"): {e}",
                        p.relation
                    )
                });
                Some((p.clone(), child))
            })
            .collect();
        let loaded = joins
            .iter()
            .map(|j| (relation_path(j.alias), j.target.table))
            .chain(prefetch.iter().map(|(p, t)| (p.relation.as_str(), *t)))
            .chain(bridge.related_tables());
        for (field, target) in loaded {
            assert!(
                !self.hooks.any(target, "view"),
                "ViewSet `{table}`: `{field}` renders rows of `{target}`, which has a \"view\" hook \
                 those rows would skip. Drop the field or call .skip_object_permissions()"
            );
        }
        RenderPlan {
            bridge: Some(bridge.clone()),
            joins,
            prefetch,
            links: self.mounted_links(Some(bridge)),
            hidden_unless: bridge.hidden_unless(),
        }
    }
}
