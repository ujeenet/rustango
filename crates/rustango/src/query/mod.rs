//! Query layer for rustango.
//!
//! `QuerySet<T>` is a typed builder for `SELECT`. It joins filters with
//! `AND` and compiles to the dialect-neutral `SelectQuery` IR in
//! `rustango-core`. `UpdateBuilder<T>` does the same for `UPDATE`, and
//! `QuerySet<T>` is also the input to bulk delete.

use crate::sql::Point;
use std::borrow::Cow;
use std::collections::HashSet;
use std::marker::PhantomData;
use std::mem;

use crate::core::{
    funcs, joins, query, subquery, AggFunc, AggregateExpr, AggregateQuery, Assignment,
    CompoundBranch, DeleteQuery, DerivedSource, DistinctMode, Expr, FieldSchema, FieldType, Filter,
    GlobalScope, GroupExpr, InsertSelectQuery, IntoModelExpr, IntoOrderBy, Join, JoinKind,
    LockMode, Model, ModelEntry, ModelSchema, NullsOrder, Op, OrderItem, OrderKey, QueryError,
    RelAggKind, Relation, ScalarFn, SelectQuery, SetOp, SqlValue, SubqueryJoin, TypedAssignment,
    TypedExpr, UpdateQuery, VectorMetric, WhereExpr,
};

mod q;
pub use q::Q;

/// A lazy builder for a `SELECT` over `T`.
///
/// Filters are kept in the order you add them. Nothing touches the schema
/// until `compile` is called, so the builder never panics on bad input.
///
/// You can mix two filter shapes freely:
/// * [`Self::filter`] / [`Self::eq`] — string keys, checked at `compile`
///   time.
/// * [`Self::where_`] — typed (`User::id.gt(10)`); the column is already
///   resolved, so `compile` skips the schema lookup.
///
/// `Clone` is written by hand so a half-built queryset can be the base for
/// two different branches. The derive would add a spurious `T: Clone`
/// bound, and `T` is only a compile-time schema reference.
pub struct QuerySet<T: Model> {
    pending: Vec<PendingFilter>,
    limit: Option<i64>,
    offset: Option<i64>,
    /// DISTINCT mode. `None` emits no DISTINCT clause.
    /// See [`crate::core::DistinctMode`] for what each mode means.
    distinct: Option<DistinctMode>,
    /// FK field names registered by [`Self::select_related`]. Each one
    /// becomes a `Join` against the FK target at `compile()` time, so
    /// parents and children come back in one round trip.
    select_related: Vec<String>,
    /// Joins added by [`Self::join`]. Stored pre-built, not as field
    /// names, because the predicate is arbitrary. Appended after the
    /// `select_related` joins.
    ad_hoc_joins: Vec<Join>,
    /// Derived-table joins from [`Self::join_sub`] /
    /// [`Self::join_lateral`]. Copied straight onto the compiled
    /// [`SelectQuery::subquery_joins`].
    subquery_joins: Vec<SubqueryJoin>,
    /// Pending `ORDER BY` list. Holds `Field` entries from
    /// `.order_by(...)` / `.order_by_with_nulls(...)` and `Expr` entries
    /// from `.order_by_expr(...)`. Lowered in registration order, so
    /// chain order survives mixed builder calls.
    order_by: Vec<PendingOrderItem>,
    /// Set by [`Self::reverse`]: flip `order_by` at compile time, so the
    /// flip sees the final `distinct_on` whatever the call order.
    reversed: bool,
    /// Row-lock mode for `SELECT … FOR UPDATE`. `None` emits no lock
    /// clause.
    lock_mode: Option<LockMode>,
    /// Set-algebra branches from `.union()` / `.intersection()` /
    /// `.difference()`. Each entry is a compiled
    /// [`crate::core::CompoundBranch`]. Empty emits a plain SELECT; `Err`
    /// is the first branch that did not compile, and every terminal's error.
    compound: Result<Vec<CompoundBranch>, QueryError>,
    /// Head-branch `ORDER BY`, frozen at the first set-op call.
    /// `order_by` / `limit` / `offset` set BEFORE the first set-op belong
    /// to the first queryset only.
    /// Freezing them here lets anything chained after the set-op apply
    /// to the combined result. Empty until the first set-op call.
    head_order_by: Vec<PendingOrderItem>,
    /// Head-branch `LIMIT`, frozen at the first set-op call.
    /// See [`Self::head_order_by`].
    head_limit: Option<i64>,
    /// Head-branch `OFFSET`, frozen at the first set-op call.
    /// See [`Self::head_order_by`].
    head_offset: Option<i64>,
    /// The first queryset's shape, frozen at the first set-op call.
    /// See [`Self::refuse_late_calls`].
    head_shape: Option<HeadShape>,
    /// `.none()` short-circuit. When `true`, every terminal op
    /// compiles to a statement that matches nothing: SELECT gets
    /// `LIMIT 0`; UPDATE / DELETE get an `IS NULL` test against the
    /// NOT NULL primary key. Later calls still accumulate filters and
    /// orderings; the queryset stays empty.
    is_none: bool,
    /// Scope names from `T::SCHEMA.global_scopes` to skip on this
    /// queryset. Empty keeps every
    /// scope active. Populated by [`Self::without_global_scope`], and
    /// ignored when [`Self::disable_all_global_scopes`] is set.
    disabled_global_scopes: Vec<&'static str>,
    /// When `true`, skip every scope on `T::SCHEMA.global_scopes`
    /// Set by
    /// [`Self::without_global_scopes`]. The
    /// [`Self::disabled_global_scopes`] list is then unused, but stays
    /// intact so adding a name afterwards is not surprising.
    disable_all_global_scopes: bool,
    /// Which rows of a soft-delete model this queryset reads.
    trashed: Trashed,
    /// `T::SCHEMA`, or a runtime model's schema behind a marker type.
    model: &'static ModelSchema,
    _model: PhantomData<fn() -> T>,
}

/// What the first queryset of a set operation read when it was combined.
#[derive(Debug, Clone)]
struct HeadShape {
    filters: usize,
    select_related: usize,
    joins: usize,
    subquery_joins: usize,
    distinct: Option<DistinctMode>,
    /// The scope opt-outs: names, all, and trashed rows.
    scopes: (usize, bool, Trashed),
}

/// The rows of a `#[rustango(soft_delete)]` model a queryset reads; the
/// last of `active` / `with_trashed` / `only_trashed` wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trashed {
    /// Live rows, through the implicit [`crate::core::GlobalScope::SOFT_DELETE`]
    /// scope, so the scope opt-outs lift it.
    Scoped,
    /// Live rows as a plain filter, whatever the opt-outs: `.active()`.
    Hidden,
    /// Every row: `.with_trashed()`.
    Included,
    /// Trashed rows only: `.only_trashed()`.
    Only,
}

/// One entry in the QuerySet's pending `ORDER BY` list. `Field` holds a
/// field name resolved against the schema at `compile()` time; `Expr`
/// holds an already-built expression. The list keeps registration order,
/// so mixed builder chains compose predictably.
#[derive(Debug, Clone)]
enum PendingOrderItem {
    Field {
        name: String,
        desc: bool,
        nulls: NullsOrder,
    },
    Expr {
        expr: Expr,
        desc: bool,
        nulls: NullsOrder,
    },
    /// `ORDER BY RANDOM()` / `RAND()`. The writer picks the dialect
    /// token at emit time.
    Random,
}

impl From<OrderKey<'_>> for PendingOrderItem {
    fn from(key: OrderKey<'_>) -> Self {
        match key {
            OrderKey::Name { name, desc } => Self::Field {
                name: name.to_owned(),
                desc,
                nulls: NullsOrder::Default,
            },
            OrderKey::Typed { field, desc, nulls } => Self::Field {
                name: field.to_owned(),
                desc,
                nulls,
            },
        }
    }
}

/// Filter accumulator entry. Keeps insertion order across string-keyed and
/// typed filter calls. Each entry adds one node to the final
/// `WhereExpr::And` clause.
#[derive(Clone)]
enum PendingFilter {
    /// String-keyed; resolved against the schema at `compile` time.
    Raw(RawFilter),
    /// Date-part transform lookup, such as `created__year__gte`. At
    /// resolve time the column is wrapped in the named scalar fn
    /// (`ExtractYear`, `TruncDate`, …) and compared with `value` using
    /// `op`.
    DateTransform(DateTransformFilter),
    /// Already resolved by a typed [`Column`](crate::core::Column).
    Resolved(Filter),
    /// Typed sub-expression built with `.and()` / `.or()` on the
    /// typed-column API. Already validated; adds a whole sub-tree to the
    /// WHERE clause.
    Expr(WhereExpr),
    /// Negated predicate, `NOT (<inner>)`. Backs [`QuerySet::exclude`].
    /// The inner entry resolves first, then gets wrapped in
    /// [`WhereExpr::Not`], so `exclude` supports the full lookup grammar
    /// (`__gt`, `__icontains`, …).
    Negated(Box<PendingFilter>),
    /// Relation-spanning lookup deferred from [`parse_lookup`], such as
    /// `author__profile__bio__icontains`. A pre-pass in
    /// [`QuerySet::compile`] turns it into a [`PendingFilter::Expr`] and
    /// registers the FK-chain JOINs. If one still reaches
    /// [`resolve_one_pending`], the caller is on an update, delete or
    /// aggregate path, where it is not supported, so it errors.
    RelationSpan { raw_key: String, value: SqlValue },
    /// Error held back until `compile()`. [`QuerySet::filter`] uses it
    /// when the lookup-suffix parser fails, so the builder API stays
    /// non-`Result` and the cause still surfaces.
    Error(QueryError),
}

#[derive(Debug, Clone)]
struct RawFilter {
    field: String,
    op: Op,
    value: SqlValue,
}

#[derive(Debug, Clone)]
struct DateTransformFilter {
    field: String,
    transform: ScalarFn,
    op: Op,
    value: SqlValue,
}

#[derive(Debug, Clone)]
struct RawAssignment {
    field: String,
    value: SqlValue,
}

/// Staged `field = <expression>` assignment for the [`F()`] SET path.
/// `field` is the Rust-side name, resolved against the schema at
/// `compile()` time. `value` is an [`crate::core::Expr`] tree that may
/// hold column refs and arithmetic. Resolves to
/// [`crate::core::Assignment`].
///
/// [`F()`]: crate::core::F
#[derive(Debug, Clone)]
struct RawExprAssignment {
    field: String,
    value: Expr,
}

impl<T: Model> Default for QuerySet<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Model> Clone for QuerySet<T> {
    fn clone(&self) -> Self {
        Self {
            pending: self.pending.clone(),
            limit: self.limit,
            offset: self.offset,
            distinct: self.distinct.clone(),
            select_related: self.select_related.clone(),
            ad_hoc_joins: self.ad_hoc_joins.clone(),
            subquery_joins: self.subquery_joins.clone(),
            order_by: self.order_by.clone(),
            reversed: self.reversed,
            lock_mode: self.lock_mode.clone(),
            compound: self.compound.clone(),
            head_order_by: self.head_order_by.clone(),
            head_limit: self.head_limit,
            head_offset: self.head_offset,
            head_shape: self.head_shape.clone(),
            is_none: self.is_none,
            disabled_global_scopes: self.disabled_global_scopes.clone(),
            disable_all_global_scopes: self.disable_all_global_scopes,
            trashed: self.trashed,
            model: self.model,
            _model: PhantomData,
        }
    }
}

impl<T: Model> QuerySet<T> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            limit: None,
            offset: None,
            distinct: None,
            select_related: Vec::new(),
            ad_hoc_joins: Vec::new(),
            subquery_joins: Vec::new(),
            order_by: Vec::new(),
            reversed: false,
            lock_mode: None,
            compound: Ok(Vec::new()),
            head_order_by: Vec::new(),
            head_limit: None,
            head_offset: None,
            head_shape: None,
            is_none: false,
            disabled_global_scopes: Vec::new(),
            disable_all_global_scopes: false,
            trashed: Trashed::Scoped,
            model: T::SCHEMA,
            _model: PhantomData,
        }
    }

    /// A queryset over a runtime model's schema; `T` is only a marker.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn for_schema(model: &'static ModelSchema) -> Self {
        Self {
            model,
            ..Self::new()
        }
    }

    /// Skip one named entry from
    /// [`crate::core::ModelSchema::global_scopes`] on this queryset.
    /// Repeated calls add up.
    ///
    /// Unknown names are ignored, so a call site can opt
    /// out of a scope that does not exist yet.
    #[must_use]
    pub fn without_global_scope(mut self, name: &'static str) -> Self {
        if !self.disabled_global_scopes.contains(&name) {
            self.disabled_global_scopes.push(name);
        }
        self
    }

    /// Skip *every* scope from
    /// [`crate::core::ModelSchema::global_scopes`]. Useful for admin or
    /// migration code that must see soft-deleted, unpublished or
    /// cross-tenant rows the app normally hides.
    ///
    /// Once set, later [`Self::without_global_scope`] calls change
    /// nothing: everything stays disabled on this queryset.
    #[must_use]
    pub fn without_global_scopes(mut self) -> Self {
        self.disable_all_global_scopes = true;
        self
    }

    /// Fold the schema's global scopes into the pending filter list,
    /// honouring the per-queryset opt-outs. Called at the top of every
    /// `compile*` entry point, so scope expressions go through the same
    /// resolver as any other typed filter.
    ///
    /// Scope filters are **prepended** in declared order, so the WHERE
    /// reads `scope_a AND scope_b AND <user filters>`. `AND` is
    /// commutative, so this only affects how an `EXPLAIN` trace reads.
    fn apply_global_scopes(&mut self) {
        let mut prefixed: Vec<PendingFilter> = Vec::new();
        if !self.disable_all_global_scopes {
            let mut skip = self.disabled_global_scopes.clone();
            if self.trashed != Trashed::Scoped {
                skip.push(GlobalScope::SOFT_DELETE);
            }
            let scopes = self.model.global_scope_exprs(&skip);
            prefixed.extend(scopes.into_iter().map(PendingFilter::Expr));
        }
        let explicit = match self.trashed {
            Trashed::Hidden => self.model.liveness(false),
            Trashed::Only => self.model.liveness(true),
            Trashed::Scoped | Trashed::Included => None,
        };
        prefixed.extend(explicit.map(PendingFilter::Resolved));
        if !prefixed.is_empty() {
            prefixed.append(&mut self.pending);
            self.pending = prefixed;
        }
    }

    /// After a set operation only the order, limit, offset, lock and `none`
    /// reach the merged rows. Anything else would change the first queryset
    /// alone, so it is refused. Call before the global scopes are folded in.
    fn refuse_late_calls(&self) -> Result<(), QueryError> {
        let Some(head) = &self.head_shape else {
            return Ok(());
        };
        // No `..`, here and below: a new part does not compile until it is
        // compared or known to reach the merged rows.
        let Self {
            pending,
            distinct,
            select_related,
            ad_hoc_joins,
            subquery_joins,
            disabled_global_scopes,
            disable_all_global_scopes,
            trashed,
            limit: _,
            offset: _,
            order_by: _,
            reversed: _,
            lock_mode: _,
            is_none: _,
            compound: _,
            head_order_by: _,
            head_limit: _,
            head_offset: _,
            head_shape: _,
            model,
            _model: _,
        } = self;
        let HeadShape {
            filters,
            select_related: head_related,
            joins,
            subquery_joins: head_subquery_joins,
            distinct: head_distinct,
            scopes,
        } = head;
        let late = pending.get(*filters..).unwrap_or_default();
        // A call that failed on its own says more than this refusal.
        if let Some(PendingFilter::Error(e)) =
            late.iter().find(|p| matches!(p, PendingFilter::Error(_)))
        {
            return Err(e.clone());
        }
        let opt_outs = (
            disabled_global_scopes.len(),
            *disable_all_global_scopes,
            *trashed,
        );
        let call = if !late.is_empty() {
            "a filter"
        } else if distinct != head_distinct {
            "`distinct`"
        } else if select_related.len() != *head_related {
            "`select_related`"
        } else if ad_hoc_joins.len() != *joins || subquery_joins.len() != *head_subquery_joins {
            "a join"
        } else if opt_outs != *scopes {
            "a scope or trashed-rows change"
        } else {
            return Ok(());
        };
        Err(QueryError::AfterSetOperation {
            model: model.name,
            call,
        })
    }

    /// UPDATE/DELETE carry no set operation, join or `distinct_on`; dropping
    /// one widens the write.
    fn refuse_unwritable_shape(&self) -> Result<(), QueryError> {
        // No `..`: a new part does not compile until a write carries,
        // refuses or knowingly ignores it.
        let Self {
            compound,
            ad_hoc_joins,
            subquery_joins,
            distinct,
            // Carried by the statement.
            pending: _,
            limit: _,
            offset: _,
            order_by: _,
            reversed: _,
            is_none: _,
            disabled_global_scopes: _,
            disable_all_global_scopes: _,
            trashed: _,
            // Set only with a set operation.
            head_order_by: _,
            head_limit: _,
            head_offset: _,
            head_shape: _,
            // Choose no rows.
            select_related: _,
            lock_mode: _,
            model,
            _model: _,
        } = self;
        let model = model.name;
        if !compound.as_ref().map_err(Clone::clone)?.is_empty() {
            return Err(QueryError::SetOperationDml { model });
        }
        if !ad_hoc_joins.is_empty() || !subquery_joins.is_empty() {
            return Err(QueryError::JoinDml { model });
        }
        match distinct {
            Some(DistinctMode::On(_)) => Err(QueryError::DistinctOnDml { model }),
            // Whole rows with their key: no two are equal.
            Some(DistinctMode::All) | None => Ok(()),
        }
    }

    /// A queryset that matches zero rows. Handy as a
    /// safe base for conditional filters, such as
    /// `if !user.has_perm { qs = qs.none() }`.
    ///
    /// SELECT compiles to `LIMIT 0`. UPDATE / DELETE add an `IS NULL`
    /// test against the NOT NULL primary key, so no row matches.
    #[must_use]
    pub fn none(mut self) -> Self {
        self.is_none = true;
        self
    }

    /// Emit `SELECT DISTINCT ...`. Behaves the
    /// same on every dialect. Add `.order_by(...)` to decide which row
    /// of a duplicate group survives; without it the order is undefined.
    ///
    /// For "first row per group", use [`Self::distinct_on`].
    #[must_use]
    pub fn distinct(mut self) -> Self {
        self.distinct = Some(DistinctMode::All);
        self
    }

    /// Distinct on named fields; a column name works too. Emits `DISTINCT ON (col1, col2)` on
    /// Postgres. On MySQL / SQLite it lowers to a `ROW_NUMBER() OVER
    /// (PARTITION BY cols ORDER BY <order_by>)` subquery. All three give
    /// "first row per group", and the queryset's `ORDER BY` decides
    /// which row is first.
    ///
    /// The columns must come first in `.order_by(...)`.
    /// Otherwise `.compile()` returns
    /// [`QueryError::DistinctOnOrderByMismatch`]. Empty `fields`
    /// returns [`QueryError::DistinctOnEmpty`]; use
    /// [`Self::distinct`] for that instead.
    #[must_use]
    pub fn distinct_on(mut self, fields: &[&'static str]) -> Self {
        self.distinct = Some(DistinctMode::On(fields.to_vec()));
        self
    }

    /// Take a row lock. Emits `SELECT … FOR UPDATE` on
    /// Postgres and MySQL 8+. SQLite has no row-lock syntax, so it is a
    /// no-op there.
    ///
    /// Run it inside a transaction. `FOR UPDATE` outside one does
    /// nothing on Postgres and errors on MySQL. Open one with
    /// [`crate::sql::write_transaction`], then call
    /// `.fetch_on(&mut tx)`. On SQLite that takes the database write lock
    /// at `BEGIN`; a [`crate::sql::transaction_pool`] one locks nothing
    /// until it writes, so two readers see the same row.
    ///
    /// The defaults ([`crate::core::LockMode::default`]) emit plain
    /// `FOR UPDATE`. Use the methods below to set individual flags.
    #[must_use]
    pub fn select_for_update(mut self) -> Self {
        self.lock_mode = Some(LockMode::default());
        self
    }

    /// Take a shared row lock: others can still read the rows and lock them
    /// with `for_share` too, but nobody can change them until your
    /// transaction ends. Emits `FOR SHARE` on Postgres and MySQL 8,
    /// `LOCK IN SHARE MODE` on MariaDB, and nothing on SQLite.
    ///
    /// It goes with the same methods and needs a transaction like
    /// [`Self::select_for_update`], and keeps `skip_locked`, `nowait` and
    /// `of` set before it. [`Self::no_key`] has no effect on it. When both
    /// are called, the last one picks the kind of lock.
    ///
    /// Do not change the rows yourself under it: two transactions that
    /// share a row and both write it deadlock. Use `select_for_update` there.
    #[must_use]
    pub fn for_share(mut self) -> Self {
        let mut lock = self.lock_mode.take().unwrap_or_default();
        lock.share = true;
        self.lock_mode = Some(lock);
        self
    }

    /// Whether a `union`, `intersection` or `difference` was called.
    pub(crate) fn has_set_operation(&self) -> bool {
        self.head_shape.is_some()
    }

    /// Whether a row lock (`FOR UPDATE` / `FOR SHARE`) is set.
    pub(crate) fn is_locking(&self) -> bool {
        self.lock_mode.is_some()
    }

    /// PG / MySQL 8+: add `SKIP LOCKED` — the "claim the next free row"
    /// pattern. Rows another transaction holds are skipped instead of
    /// blocking. No effect on SQLite. Implies
    /// [`Self::select_for_update`] unless [`Self::for_share`] is set.
    #[must_use]
    pub fn skip_locked(mut self) -> Self {
        let mut lock = self.lock_mode.take().unwrap_or_default();
        lock.skip_locked = true;
        self.lock_mode = Some(lock);
        self
    }

    /// PG / MySQL 8+: add `NOWAIT` — return a driver error at once if
    /// any matching row is locked. The database forbids it together
    /// with `SKIP LOCKED`, so if both are set the writer emits
    /// `SKIP LOCKED`. Implies [`Self::select_for_update`]
    /// unless [`Self::for_share`] is set.
    #[must_use]
    pub fn nowait(mut self) -> Self {
        let mut lock = self.lock_mode.take().unwrap_or_default();
        lock.nowait = true;
        self.lock_mode = Some(lock);
        self
    }

    /// PG 9.3+: `FOR NO KEY UPDATE` instead of `FOR UPDATE`. A weaker
    /// lock that does not block writers leaving the row's PK and unique
    /// columns alone. Good for busy update paths that never change
    /// indexed columns. MySQL has no equivalent, so the writer falls
    /// back to `FOR UPDATE`.
    #[must_use]
    pub fn no_key(mut self) -> Self {
        let mut lock = self.lock_mode.take().unwrap_or_default();
        lock.no_key = true;
        self.lock_mode = Some(lock);
        self
    }

    /// PG 9.3+ / MySQL 8.0.1+: `FOR UPDATE OF table1, table2, …` — lock
    /// only the named tables when the query joins. Without `OF` the
    /// lock covers every joined table the result touches. MariaDB has no
    /// `OF` and locks them all; no-op on SQLite.
    ///
    /// Each call appends. Pass base table names or join aliases.
    #[must_use]
    pub fn of(mut self, tables: &[&'static str]) -> Self {
        let mut lock = self.lock_mode.take().unwrap_or_default();
        lock.of.extend_from_slice(tables);
        self.lock_mode = Some(lock);
        self
    }

    /// Stop the writer from warning that SQLite has no row locks.
    ///
    /// SQLite has no `FOR UPDATE` syntax, so the lock modifiers are
    /// dropped. The writer logs a `tracing::warn!` by default, so nobody
    /// chases a phantom concurrency bug on a SQLite fixture. Call this
    /// when SQLite's single global write lock is enough for you.
    ///
    /// No effect on PG / MySQL; locks emit normally there.
    #[must_use]
    pub fn silent_on_sqlite(mut self) -> Self {
        let mut lock = self.lock_mode.take().unwrap_or_default();
        lock.silent_on_sqlite = true;
        self.lock_mode = Some(lock);
        self
    }

    /// Combines this queryset with `other`
    /// using SQL `UNION`, which removes duplicates. Both target model
    /// `T`, so the column shape always matches.
    ///
    /// Every `.union()` / `.union_all()` call appends another branch.
    /// Mixing in `intersection` or `difference` is allowed; SQL
    /// evaluates the chain left to right.
    ///
    /// `.order_by()` / `.limit()` / `.offset()` called AFTER `.union()`
    /// apply to the combined result. The same calls BEFORE it apply to
    /// the first queryset only. Each
    /// branch keeps its own clauses, because every component is wrapped
    /// in an aliased derived table (`SELECT * FROM (…) AS
    /// __rustango_bN`) on all three backends.
    ///
    /// Works on every supported backend.
    ///
    /// A filter, join, `distinct`, `select_related` or scope change AFTER it
    /// fails `compile()` with [`QueryError::AfterSetOperation`], as it would
    /// reach the first queryset only: call it on each queryset first.
    ///
    /// A branch that does not compile, such as one with a misspelled
    /// column or a negative limit, fails this queryset's `compile()`.
    #[must_use]
    pub fn union(self, other: QuerySet<T>) -> Self {
        self.add_compound(SetOp::Union, other)
    }

    /// `UNION ALL` — combine without removing duplicates. Cheaper than
    /// [`Self::union`] because the database skips the DISTINCT pass.
    /// Use it when you know the branches do not overlap.
    #[must_use]
    pub fn union_all(self, other: QuerySet<T>) -> Self {
        self.add_compound(SetOp::UnionAll, other)
    }

    /// Rows present in BOTH
    /// querysets. Postgres, SQLite and MySQL 8.0.31+.
    #[must_use]
    pub fn intersection(self, other: QuerySet<T>) -> Self {
        self.add_compound(SetOp::Intersection, other)
    }

    /// Emits `EXCEPT`: rows in this
    /// queryset but not in `other`. Postgres, SQLite and MySQL 8.0.31+.
    #[must_use]
    pub fn difference(self, other: QuerySet<T>) -> Self {
        self.add_compound(SetOp::Difference, other)
    }

    /// Set-algebra entry point that takes an already-compiled
    /// `SelectQuery` branch. Use it when building the branch may fail
    /// and you want to handle that error yourself. The operator
    /// argument covers union, union_all, intersection and difference.
    ///
    /// ```ignore
    /// // Caller wants to handle the branch's compile error explicitly:
    /// let branch = Post::objects()
    ///     .filter("typo_field__lt", 100_i64)  // may fail
    ///     .compile()?;                         // → Result
    /// let qs = Post::objects()
    ///     .where_(Post::active.eq(true))
    ///     .with_compound(SetOp::Union, branch);
    /// ```
    #[must_use]
    pub fn with_compound(self, op: SetOp, branch: SelectQuery) -> Self {
        self.add_compound_compiled(op, branch)
    }

    /// Shared lowering for [`Self::union`], [`Self::union_all`],
    /// [`Self::intersection`] and [`Self::difference`]. A branch that
    /// fails to compile leaves its error for `compile()`; the first wins.
    fn add_compound(mut self, op: SetOp, other: QuerySet<T>) -> Self {
        match other.compile() {
            Ok(branch) => self.add_compound_compiled(op, branch),
            Err(e) => {
                if self.compound.is_ok() {
                    self.compound = Err(e);
                }
                self
            }
        }
    }

    fn add_compound_compiled(mut self, op: SetOp, branch: SelectQuery) -> Self {
        // The first set-op call freezes the pre-union ORDER BY / LIMIT /
        // OFFSET into the head slots: those clauses belong to the first
        // queryset. Clearing the live slots means anything chained after
        // this point applies to the combined result. Later set-op calls
        // leave the frozen head alone.
        if self.compound.as_ref().is_ok_and(Vec::is_empty) {
            self.apply_reverse();
            self.head_order_by = mem::take(&mut self.order_by);
            self.head_limit = self.limit.take();
            self.head_offset = self.offset.take();
            // `none` before the set operation empties the first queryset only.
            if mem::take(&mut self.is_none) {
                self.head_limit = Some(0);
            }
            self.head_shape = Some(HeadShape {
                filters: self.pending.len(),
                select_related: self.select_related.len(),
                joins: self.ad_hoc_joins.len(),
                subquery_joins: self.subquery_joins.len(),
                distinct: self.distinct.clone(),
                scopes: (
                    self.disabled_global_scopes.len(),
                    self.disable_all_global_scopes,
                    self.trashed,
                ),
            });
        }
        if let Ok(branches) = &mut self.compound {
            branches.push(CompoundBranch {
                op,
                query: Box::new(branch),
            });
        }
        self
    }

    /// Append `ORDER BY` columns. Calls compose: later ones append
    /// after earlier ones.
    ///
    /// Strict: typed keys, checked at build time, with optional NULL
    /// placement. Relaxed: `(field_name, desc)` pairs, checked at
    /// `compile()`. See [`IntoOrderBy`](crate::core::IntoOrderBy).
    ///
    /// ```no_run
    /// # #[derive(rustango::Model)]
    /// # #[rustango(table = "doc_ob_post")]
    /// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub category: i64,
    /// #     pub published_at: Option<chrono::DateTime<chrono::Utc>> }
    /// # fn demo() {
    /// use rustango::core::Column as _;
    /// let newest = Post::objects().order_by(Post::published_at.desc().nulls_last());
    /// let two_keys = Post::objects().order_by([Post::category.asc(), Post::published_at.desc()]);
    /// let relaxed = Post::objects().order_by(&[("category", false), ("published_at", true)]);
    /// # }
    /// # fn main() {}
    /// ```
    #[must_use]
    pub fn order_by<'n>(mut self, items: impl IntoOrderBy<'n, T>) -> Self {
        self.order_by.extend(
            items
                .into_order_keys()
                .into_iter()
                .map(PendingOrderItem::from),
        );
        self
    }

    /// **Replace** the accumulated `ORDER BY` list instead of appending
    /// to it like [`Self::order_by`]. Use it to override a default
    /// ordering that came from a base queryset or manager:
    ///
    /// ```ignore
    /// let qs = Post::objects()
    ///     .with_default_order()                          // model's default
    ///     .reorder(&[("created_at", true)]);             // wipes default
    /// ```
    ///
    /// Pass an empty slice, `.reorder(&[])`, to clear every sort key.
    #[must_use]
    pub fn reorder<'n>(mut self, items: impl IntoOrderBy<'n, T>) -> Self {
        self.order_by.clear();
        self.reversed = false;
        self.order_by(items)
    }

    /// Shortcut for `ORDER BY <col> DESC`. Appends to the existing
    /// list; call [`Self::reorder`] first to replace it.
    ///
    /// [`Self::latest`] is the async fetcher, so the chainable form
    /// uses this name.
    ///
    /// ```ignore
    /// Post::objects().order_by_desc("created_at").fetch(&pool).await?;
    /// // SELECT ... FROM post ORDER BY created_at DESC
    /// ```
    #[must_use]
    pub fn order_by_desc(self, column: &str) -> Self {
        self.order_by(&[(column, true)])
    }

    /// Single-column shortcut for `ORDER BY <col> ASC`. Appends to the
    /// existing ORDER BY list.
    ///
    /// Counterpart of [`Self::order_by_desc`].
    ///
    /// ```ignore
    /// Post::objects().order_by_asc("created_at").fetch(&pool).await?;
    /// // SELECT ... FROM post ORDER BY created_at ASC
    /// ```
    #[must_use]
    pub fn order_by_asc(self, column: &str) -> Self {
        self.order_by(&[(column, false)])
    }

    /// Apply the schema's `default_order` for `T`. Each entry from
    /// `#[rustango(default_order = "...")]` is prepended to the pending
    /// ORDER BY list, so a later `.order_by(...)` adds secondary keys.
    ///
    /// **You must opt in per query.** A model's default order is not
    /// applied on its own; every queryset starts unsorted. This keeps
    /// `.count()`, `.exists()` and
    /// `.delete()` from paying for a sort they do not need.
    ///
    /// A no-op when the model has no `default_order`, and calling it
    /// twice does not duplicate the entries.
    #[must_use]
    pub fn with_default_order(mut self) -> Self {
        let model = self.model;
        // Build the new entries first so we can pre-pend them.
        let new_entries: Vec<PendingOrderItem> = model
            .default_order
            .iter()
            .map(|(name, desc)| PendingOrderItem::Field {
                name: (*name).to_owned(),
                desc: *desc,
                nulls: NullsOrder::Default,
            })
            .collect();
        if new_entries.is_empty() {
            return self;
        }
        // Idempotency check: if the head of `order_by` already matches
        // the model's default sequence, skip re-prepending.
        let already_applied = self.order_by.len() >= new_entries.len()
            && self
                .order_by
                .iter()
                .zip(new_entries.iter())
                .all(|(a, b)| match (a, b) {
                    (
                        PendingOrderItem::Field {
                            name: an, desc: ad, ..
                        },
                        PendingOrderItem::Field {
                            name: bn, desc: bd, ..
                        },
                    ) => an == bn && ad == bd,
                    _ => false,
                });
        if already_applied {
            return self;
        }
        // Pre-pend.
        let mut combined = new_entries;
        combined.extend(self.order_by.drain(..));
        self.order_by = combined;
        self
    }

    /// Order by the PK when nothing else orders the rows, so LIMIT and
    /// OFFSET page through a stable sequence.
    #[must_use]
    pub(crate) fn ordered_or_by_pk(self) -> Self {
        match self.model.primary_key() {
            Some(pk) if self.order_by.is_empty() => self.reorder(&[(pk.name, false)]),
            _ => self,
        }
    }

    /// Clear every accumulated `ORDER BY` entry, whatever added it
    /// (`.order_by(...)`, `.order_by_expr(...)`,
    /// `.with_default_order()`). Use it to drop the default order of a
    /// queryset you got from a builder helper.
    #[must_use]
    pub fn unordered(mut self) -> Self {
        self.order_by.clear();
        self.reversed = false;
        self
    }

    /// Append `ORDER BY` columns and say where NULLs go. PG and SQLite
    /// emit the `NULLS …` keyword. MySQL has no such syntax, so it
    /// sorts by `<col> IS NULL` first instead.
    ///
    /// ```ignore
    /// use rustango::core::NullsOrder;
    /// Post::objects()
    ///     .order_by_with_nulls(&[("published_at", true, NullsOrder::Last)])
    ///     .fetch(&pool).await?;
    /// ```
    ///
    /// Composes with `.order_by(...)`: entries from both methods appear
    /// in the `ORDER BY` clause in **registration order**. The strict
    /// form is `.order_by(Post::published_at.desc().nulls_last())`.
    #[must_use]
    pub fn order_by_with_nulls(mut self, items: &[(&'static str, bool, NullsOrder)]) -> Self {
        for (field, desc, nulls) in items {
            self.order_by.push(PendingOrderItem::Field {
                name: (*field).to_owned(),
                desc: *desc,
                nulls: *nulls,
            });
        }
        self
    }

    /// Append an `ORDER BY` item over an expression: `Post::a.f() +
    /// Post::b.f()`, `lower(F("title"))`, `case(...)`. A column of
    /// another model does not compile; see
    /// [`IntoModelExpr`](crate::core::IntoModelExpr).
    ///
    /// `desc = true` gives `DESC`. NULL placement follows the dialect
    /// default; use [`Self::order_by_expr_with_nulls`] to pin it.
    #[must_use]
    pub fn order_by_expr(mut self, expr: impl IntoModelExpr<T>, desc: bool) -> Self {
        self.order_by.push(PendingOrderItem::Expr {
            expr: expr.into_model_expr(),
            desc,
            nulls: NullsOrder::Default,
        });
        self
    }

    /// Order rows by pgvector distance from `query` to the `column`
    /// vector. Distance ascends, so the **nearest** rows come first for
    /// every metric.
    ///
    /// Emits `ORDER BY <column> <op> $vec`, where `<op>` is the pgvector
    /// operator for `metric` (`<->`, `<=>`, `<#>`). **PG only**: the
    /// writer raises `OpNotSupportedInDialect` on MySQL / SQLite. Add
    /// `.limit(k)`, or use [`Self::k_nearest`], for a k-NN query. The
    /// column should be a [`crate::sql::Vector`] field.
    ///
    /// ```ignore
    /// use rustango::core::VectorMetric;
    /// // 5 nearest documents to `query_embedding` by cosine distance.
    /// let hits = Doc::objects()
    ///     .order_by_distance("embedding", query_embedding, VectorMetric::Cosine)
    ///     .limit(5)
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn order_by_distance(
        self,
        column: &'static str,
        query: Vec<f32>,
        metric: VectorMetric,
    ) -> Self {
        let expr = Expr::BinOp {
            left: Box::new(Expr::Column(column)),
            op: metric.to_binop(),
            right: Box::new(Expr::Literal(SqlValue::Vector(query))),
        };
        self.order_by_expr(expr, /*desc=*/ false)
    }

    /// k-nearest-neighbour shortcut: [`Self::order_by_distance`] plus
    /// `.limit(k)`. Returns the `k` rows closest to `query` under
    /// `metric`. **PG only.**
    ///
    /// ```ignore
    /// use rustango::core::VectorMetric;
    /// let top3 = Doc::objects()
    ///     .k_nearest("embedding", query_embedding, 3, VectorMetric::L2)
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn k_nearest(
        self,
        column: &'static str,
        query: Vec<f32>,
        k: i64,
        metric: VectorMetric,
    ) -> Self {
        self.order_by_distance(column, query, metric).limit(k)
    }

    /// PostGIS nearest-first ordering: `ORDER BY ST_Distance(<column>,
    /// <point>)` ascending. Add `.limit(k)` for a k-nearest query.
    /// `column` should be a `#[rustango(geometry(...))]` field.
    /// **PG / PostGIS only**: MySQL and SQLite raise
    /// `OpNotSupportedInDialect` at compile time.
    ///
    /// ```ignore
    /// // The 5 places nearest to `here`.
    /// let near = Place::objects()
    ///     .order_by_distance_to("location", here)
    ///     .limit(5)
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn order_by_distance_to(self, column: &'static str, point: Point) -> Self {
        let expr = funcs::st_distance(Expr::Column(column), point);
        self.order_by_expr(expr, /*desc=*/ false)
    }

    /// PostGIS "within radius" filter: `WHERE ST_DWithin(<column>,
    /// <point>, <distance>)`. `distance` uses the column's SRID units,
    /// which is degrees for SRID 4326. For metres, cast to
    /// `::geography` in raw SQL. **PG / PostGIS only.**
    ///
    /// ```ignore
    /// // Places within ~1km (in degrees) of `here`.
    /// let nearby = Place::objects()
    ///     .filter_dwithin("location", here, 0.01)
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn filter_dwithin(self, column: &'static str, point: Point, distance: f64) -> Self {
        let pred = WhereExpr::ExprCompare {
            lhs: funcs::st_dwithin(
                Expr::Column(column),
                point,
                Expr::Literal(SqlValue::F64(distance)),
            ),
            op: Op::Eq,
            rhs: Expr::Literal(SqlValue::Bool(true)),
        };
        self.where_raw(pred)
    }

    /// Same as [`Self::order_by_expr`], but with an explicit
    /// `NullsOrder`.
    #[must_use]
    pub fn order_by_expr_with_nulls(
        mut self,
        expr: impl IntoModelExpr<T>,
        desc: bool,
        nulls: NullsOrder,
    ) -> Self {
        self.order_by.push(PendingOrderItem::Expr {
            expr: expr.into_model_expr(),
            desc,
            nulls,
        });
        self
    }

    /// `ORDER BY RANDOM()` (PG / SQLite) or `ORDER BY RAND()` (MySQL).
    /// Good for "random N rows" needs
    /// such as banner rotation or sampling.
    ///
    /// ```ignore
    /// // Three random posts.
    /// Post::objects()
    ///     .order_random()
    ///     .limit(3)
    ///     .fetch(&pool).await?;
    /// ```
    ///
    /// **Cost**: this forces a full table scan and an in-memory sort on
    /// a random key per row. No index can help. On tables much larger
    /// than memory, use `WHERE pk >= <random_offset> LIMIT N` instead,
    /// which can range-scan an index, and accept that the rows come out
    /// next to each other by primary key.
    ///
    /// It composes with other `.order_by*` calls: the random key only
    /// breaks ties. Most callers want [`Self::reorder`] first.
    #[must_use]
    pub fn order_random(mut self) -> Self {
        self.order_by.push(PendingOrderItem::Random);
        self
    }

    /// Flips the `ORDER BY` the queryset ends up with, as
    /// [`Self::flip_order_by`] (the flip `last` uses), at compile time: call
    /// order against `order_by` / `distinct_on` does not matter. Twice
    /// cancels; `reorder`, `unordered` and `reorder` reset it.
    /// No-op when nothing orders the rows.
    ///
    /// ```ignore
    /// // newest first
    /// let q = Post::objects()
    ///     .order_by(&[("published_at", true)]);
    /// // oldest first — same predicate set, flipped sort
    /// let r = q.reverse();
    /// ```
    #[must_use]
    pub fn reverse(mut self) -> Self {
        self.reversed = !self.reversed;
        self
    }

    /// Apply a pending [`Self::reverse`] to `order_by`, once.
    fn apply_reverse(&mut self) {
        if mem::take(&mut self.reversed) {
            *self = mem::take(self).flip_order_by();
        }
    }

    /// Flip every ordering direction in place. `last` uses it to take
    /// the first row of the reversed sort, which avoids `OFFSET` plus
    /// `COUNT(*)` and works on every dialect. It also swaps
    /// `NullsOrder::First` and `NullsOrder::Last`, so NULLs stay at the
    /// same logical end. Under `.distinct_on(cols)` only the leading
    /// `cols` keys flip, so each group keeps the row it picked.
    #[must_use]
    pub fn flip_order_by(mut self) -> Self {
        let keys = match &self.distinct {
            Some(DistinctMode::On(cols)) => cols.len(),
            _ => self.order_by.len(),
        };
        for entry in self.order_by.iter_mut().take(keys) {
            match entry {
                PendingOrderItem::Field { desc, nulls, .. }
                | PendingOrderItem::Expr { desc, nulls, .. } => {
                    *desc = !*desc;
                    *nulls = match *nulls {
                        NullsOrder::First => NullsOrder::Last,
                        NullsOrder::Last => NullsOrder::First,
                        NullsOrder::Default => NullsOrder::Default,
                    };
                }
                // Random has no direction or NULLS clause to flip.
                PendingOrderItem::Random => {}
            }
        }
        self
    }

    /// Whether a limit or offset is set, on the query or its head branch.
    /// An `offset` with no limit and no set-op slice: the window is the tail.
    pub(crate) fn is_offset_only(&self) -> bool {
        self.offset.is_some()
            && self.limit.is_none()
            && self.head_limit.is_none()
            && self.head_offset.is_none()
    }

    /// What `last` reads: its row is the last one of the second queryset. A
    /// first one must find a row, else there is no last row.
    pub(crate) fn last_row(self) -> (Option<Self>, Self) {
        let from_the_end = |qs: Self| qs.ordered_or_by_pk().flip_order_by().limit(1);
        // A non-empty tail ends at the table's last row: two bounded reads.
        if self.is_offset_only() {
            let any = self.clone().limit(1);
            let whole = Self {
                offset: None,
                ..self
            };
            return (Some(any), from_the_end(whole));
        }
        // Flipping would move the window to the other end of the table.
        if self.is_sliced() {
            return (None, self.ordered_or_by_pk());
        }
        (None, from_the_end(self))
    }

    /// The [`limit`](Self::limit) set on it.
    pub(crate) fn limit_set(&self) -> Option<i64> {
        self.limit
    }

    pub(crate) fn is_sliced(&self) -> bool {
        self.limit.is_some()
            || self.offset.is_some()
            || self.head_limit.is_some()
            || self.head_offset.is_some()
    }

    /// Whether any `ORDER BY` item is registered.
    #[must_use]
    pub fn has_order_by(&self) -> bool {
        !self.order_by.is_empty()
    }

    /// Load a `ForeignKey<Parent>` field with a `LEFT JOIN`, in the
    /// same query. Pass the typed column (`Post::author`; only a
    /// `ForeignKey` column compiles) or the field path on `T`
    /// (`"author"`, `"author__country"`). `fetch_on` then returns rows
    /// whose `ForeignKey<Parent>` is already loaded, from a single
    /// query, with no N+1.
    ///
    /// ```ignore
    /// let posts: Vec<Post> = Post::objects()
    ///     .select_related(Post::author)
    ///     .fetch_on(conn).await?;
    /// // post.author.value() is Some(author)
    /// ```
    ///
    /// Calls compose: each adds another `LEFT JOIN` to the same SELECT.
    /// For a path, the schema check — field exists, is an FK, target has
    /// a primary key — runs at `compile()` time.
    #[must_use]
    pub fn select_related(mut self, field: impl crate::core::RelatedField<T>) -> Self {
        self.select_related.push(field.related_name());
        self
    }

    /// Append a fully specified [`crate::core::Join`]. Unlike
    /// [`select_related`], which builds joins from FK metadata, you
    /// choose the join kind, alias, predicate and projected columns.
    /// The predicate is any [`WhereExpr`]; its columns qualify against
    /// the joined alias by default, or against another alias via
    /// [`crate::core::Expr::AliasedColumn`].
    ///
    /// Calls compose; each JOIN lands after the `select_related` ones.
    /// Aliases must be unique within the queryset.
    ///
    /// ```ignore
    /// use rustango::core::joins::aliased;
    /// use rustango::core::{Join, Op, WhereExpr};
    ///
    /// Post::objects()
    ///     .join(Join::inner(
    ///         Comment::SCHEMA,
    ///         "c",
    ///         WhereExpr::And(vec![
    ///             WhereExpr::ExprCompare {
    ///                 lhs: aliased("c", "post_id"),
    ///                 op: Op::Eq,
    ///                 rhs: aliased("post", "id"),
    ///             },
    ///             // Filter columns inside `on` qualify to the joined
    ///             // alias (`c`) by default — no need to `aliased()` here.
    ///             Comment::is_approved.eq(true).into(),
    ///         ]),
    ///     ))
    ///     .fetch(&pool).await?;
    /// ```
    ///
    /// [`select_related`]: Self::select_related
    /// [`WhereExpr`]: crate::core::WhereExpr
    #[must_use]
    pub fn join(mut self, join: Join) -> Self {
        self.ad_hoc_joins.push(join);
        self
    }

    /// `INNER JOIN (<subquery>) AS <alias> ON <on>` — join a **derived
    /// table**.
    ///
    /// `sub` is a compiled `SelectQuery`. In `on`, name the derived
    /// table's columns and the outer table's columns with
    /// [`crate::core::joins::aliased`]. The derived table adds no
    /// columns to the SELECT, so a typed fetch still returns the base
    /// model. Works on PG, MySQL and SQLite.
    ///
    /// ```ignore
    /// use rustango::core::joins::aliased;
    /// use rustango::core::{Op, WhereExpr};
    ///
    /// // Customers who have placed at least one order.
    /// let recent = Order::objects()
    ///     .values(&["customer_id"])      // derived table: distinct customer ids
    ///     .compile()?;
    /// let with_orders = Customer::objects()
    ///     .join_sub(recent, "o", WhereExpr::ExprCompare {
    ///         lhs: aliased("o", "customer_id"),
    ///         op: Op::Eq,
    ///         rhs: aliased("customer", "id"),
    ///     })
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn join_sub(
        self,
        sub: impl Into<DerivedSource>,
        alias: &'static str,
        on: WhereExpr,
    ) -> Self {
        self.push_subquery_join(sub, alias, JoinKind::Inner, on, /*lateral=*/ false)
    }

    /// `LEFT JOIN (<subquery>) AS <alias> ON <on>` — the left-join form
    /// of [`Self::join_sub`].
    #[must_use]
    pub fn left_join_sub(
        self,
        sub: impl Into<DerivedSource>,
        alias: &'static str,
        on: WhereExpr,
    ) -> Self {
        self.push_subquery_join(sub, alias, JoinKind::Left, on, /*lateral=*/ false)
    }

    /// `INNER JOIN LATERAL (<subquery>) AS <alias> ON <on>`.
    /// The subquery may read columns from the outer
    /// query, which is how you get "top-N rows per group". Put that
    /// correlation in the subquery's own `WHERE`, using
    /// [`crate::core::joins::aliased`] against the outer table, and
    /// pass `WhereExpr::And(vec![])` as `on` to emit `ON true`.
    ///
    /// **PostgreSQL and MySQL 8.0.14+ only.** SQLite has no `LATERAL`,
    /// so the writer raises
    /// [`crate::sql::SqlError::LateralJoinNotSupported`].
    #[must_use]
    pub fn join_lateral(
        self,
        sub: impl Into<DerivedSource>,
        alias: &'static str,
        on: WhereExpr,
    ) -> Self {
        self.push_subquery_join(sub, alias, JoinKind::Inner, on, /*lateral=*/ true)
    }

    /// `LEFT JOIN LATERAL (<subquery>) AS <alias> ON <on>` — the
    /// left-join form of [`Self::join_lateral`].
    /// Keeps every outer row even when the lateral
    /// subquery returns none, as in "latest order per customer,
    /// including customers with no orders". **PG / MySQL only.**
    #[must_use]
    pub fn left_join_lateral(
        self,
        sub: impl Into<DerivedSource>,
        alias: &'static str,
        on: WhereExpr,
    ) -> Self {
        self.push_subquery_join(sub, alias, JoinKind::Left, on, /*lateral=*/ true)
    }

    /// Shared builder for the four derived-table join methods.
    #[must_use]
    fn push_subquery_join(
        mut self,
        sub: impl Into<DerivedSource>,
        alias: &'static str,
        kind: JoinKind,
        on: WhereExpr,
        lateral: bool,
    ) -> Self {
        self.subquery_joins.push(SubqueryJoin {
            subquery: sub.into(),
            alias,
            kind,
            on,
            lateral,
        });
        self
    }

    /// Cap the number of returned rows. A later call replaces the cap.
    /// A negative `n` fails `compile()`.
    #[must_use]
    pub fn limit(mut self, n: i64) -> Self {
        self.limit = Some(n);
        self
    }

    /// Skip the first `n` rows. Pair with [`limit`](Self::limit) for paging.
    /// A negative `n` fails `compile()`.
    #[must_use]
    pub fn offset(mut self, n: i64) -> Self {
        self.offset = Some(n);
        self
    }

    /// 1-based `page` of `per_page` rows, inside the queryset's own limit
    /// and offset.
    pub(crate) fn page_within(self, page: i64, per_page: i64) -> Self {
        let skip = list_params::page_offset(page, per_page);
        let rows = match self.limit {
            Some(cap) if per_page > 0 => per_page.min(cap.saturating_sub(skip).max(0)),
            _ => per_page,
        };
        let offset = self.offset.unwrap_or(0).saturating_add(skip);
        self.limit(rows).offset(offset)
    }

    /// Append a `WHERE field <op> value` predicate with an explicit
    /// `Op`. Use it when you already know the operator; for the
    /// `filter("field__lookup", value)` shape see [`Self::filter`].
    ///
    /// `field` is the Rust-side field name. The column is looked up in
    /// the schema at compile time.
    #[must_use]
    pub fn filter_op(
        mut self,
        field: impl Into<String>,
        op: Op,
        value: impl Into<SqlValue>,
    ) -> Self {
        self.pending.push(PendingFilter::Raw(RawFilter {
            field: field.into(),
            op,
            value: value.into(),
        }));
        self
    }

    /// Append a `WHERE` predicate. Parses a `"field"` or
    /// `"field__lookup"` key and picks the matching `Op`.
    ///
    /// | Suffix | SQL | Value treatment |
    /// |---|---|---|
    /// | (none) / `__exact` | `<col> = ?` | as-is; `None` gives `<col> IS NULL` |
    /// | `__iexact` | `<col> ILIKE ?` | as-is (no wildcards) |
    /// | `__contains` | `<col> LIKE ?` | wrap `%value%` (a JSON column's text); a `SqlValue::Json` value is JSON containment (`@>`) |
    /// | `__icontains` | `<col> ILIKE ?` | wrap `%value%` |
    /// | `__startswith` | `<col> LIKE ?` | wrap `value%` |
    /// | `__istartswith` | `<col> ILIKE ?` | wrap `value%` |
    /// | `__endswith` | `<col> LIKE ?` | wrap `%value` |
    /// | `__iendswith` | `<col> ILIKE ?` | wrap `%value` |
    /// | `__like` / `__ilike` / `__not_like` / `__not_ilike` | `<col> [NOT] (I)LIKE ?` | value bound verbatim — caller controls `%` / `_` placement. |
    /// | `__gt` / `__gte` / `__lt` / `__lte` | direct map | as-is |
    /// | `__ne` | `<col> <> ?` | as-is; `None` gives `<col> IS NOT NULL` |
    /// | `__in` | `<col> IN (...)` | value must be `SqlValue::List` |
    /// | `__not_in` | `<col> NOT IN (...)` | value must be `SqlValue::List`. |
    /// | `__isnull` | `<col> IS NULL` / `IS NOT NULL` | value must be `bool` |
    /// | `__between` / `__range` | `<col> BETWEEN ? AND ?` | value must be 2-element `SqlValue::List` |
    /// | `__not_between` / `__not_range` | `<col> NOT BETWEEN ? AND ?` | value must be 2-element `SqlValue::List`. |
    /// | `__year` / `__month` / `__day` / `__hour` / `__minute` / `__second` / `__quarter` / `__week` / `__week_day` | `EXTRACT(<part> FROM <col>) = ?` | scalar value matches the date part. Composes with a trailing `__gte` / `__lt` / etc. `__quarter` works on every dialect; SQLite derives it from the month. `__week` is the ISO 8601 week everywhere. |
    /// | `__date` | `DATE(<col>) = ?` | value is a `chrono::NaiveDate`; strips the time component before comparison. |
    ///
    /// ```ignore
    /// Post::objects()
    ///     .filter("title__icontains", "rust")
    ///     .filter("views__gt", 100_i64)
    ///     .filter("author_id__in", rustango::core::SqlValue::List(vec![
    ///         1_i64.into(), 2_i64.into(), 3_i64.into(),
    ///     ]))
    ///     .fetch(&pool).await?;
    /// ```
    ///
    /// Unknown suffixes surface as [`QueryError::UnknownLookup`] at
    /// `compile()`. A wrong value shape, such as `__in` with a non-list
    /// value, surfaces as [`QueryError::InvalidLookupValue`].
    ///
    /// Relation-spanning keys such as `author__name__icontains` work on
    /// the SELECT path: `compile()` adds the FK-chain JOINs for you.
    /// They are not supported on update, delete or aggregate paths,
    /// which error instead.
    #[must_use]
    pub fn filter(mut self, key: &str, value: impl Into<SqlValue>) -> Self {
        self.pending.push(parse_to_pending(key, value.into()));
        self
    }

    /// The negation of [`Self::filter`]. Each call wraps **its own**
    /// predicate in `NOT (…)`, and chained excludes AND together. The
    /// full `__lookup` grammar works here too.
    ///
    /// ```ignore
    /// Post::objects().exclude("status", "draft").fetch(&pool).await?;
    /// // with a lookup suffix:
    /// Post::objects().exclude("views__lt", 100_i64)
    /// ```
    ///
    /// **NULLs:** `NOT (col = v)` also drops rows where `col IS NULL`,
    /// because of SQL three-valued logic. To put one `NOT` over a
    /// whole group of conditions, use `where_raw(!Q(...))`.
    #[must_use]
    pub fn exclude(mut self, key: &str, value: impl Into<SqlValue>) -> Self {
        self.pending
            .push(PendingFilter::Negated(Box::new(parse_to_pending(
                key,
                value.into(),
            ))));
        self
    }

    /// Stash a builder-time error to surface at `compile()` time.
    /// Used by [`Self::filter`] when the lookup-suffix parser fails.
    fn with_pending_error(mut self, e: QueryError) -> Self {
        // `compile()`'s `resolve_pending` walk surfaces the error.
        self.pending.push(PendingFilter::Error(e));
        self
    }

    /// Shorthand for `filter_op(field, Op::Eq, value)`.
    #[must_use]
    pub fn eq(self, field: impl Into<String>, value: impl Into<SqlValue>) -> Self {
        self.filter_op(field, Op::Eq, value)
    }

    /// Filter on the model's
    /// primary key without naming the column; it comes from
    /// `T::SCHEMA.primary_key()`.
    ///
    /// ```ignore
    /// let post = Post::objects()
    ///     .where_key(42_i64)
    ///     .first(&pool).await?;
    /// ```
    ///
    /// Models without `#[rustango(primary_key)]` surface as
    /// [`QueryError::UnknownField`] (field `"<pk>"`) at compile time.
    #[must_use]
    pub fn where_key(self, pk: impl Into<SqlValue>) -> Self {
        match self.model.primary_key() {
            Some(f) => self.filter_op(f.name, Op::Eq, pk.into().fit_integer(f.ty)),
            None => self.with_pending_error(QueryError::UnknownField {
                model: T::SCHEMA.name,
                field: "<pk>".to_string(),
            }),
        }
    }

    /// The opposite of
    /// [`Self::where_key`]: matches every row whose PK is not `pk`.
    ///
    /// ```ignore
    /// let others = Post::objects()
    ///     .where_key_not(1_i64)
    ///     .fetch(&pool).await?;
    /// ```
    ///
    /// Errors as [`Self::where_key`] when the model carries no PK.
    #[must_use]
    pub fn where_key_not(self, pk: impl Into<SqlValue>) -> Self {
        match self.model.primary_key() {
            Some(f) => self.filter_op(f.name, Op::Ne, pk.into().fit_integer(f.ty)),
            None => self.with_pending_error(QueryError::UnknownField {
                model: T::SCHEMA.name,
                field: "<pk>".to_string(),
            }),
        }
    }

    /// ANDs an
    /// `EXISTS (subquery)` predicate onto this queryset's WHERE.
    ///
    /// `subquery` is an already-compiled [`SelectQuery`]. Build it from
    /// the inner model's `objects()` chain and call `.compile()`, so a
    /// column typo surfaces there. Use
    /// [`crate::core::subquery::outer_ref`] to refer to columns of the
    /// outer model.
    ///
    /// ```ignore
    /// use rustango::core::Column as _;
    /// use rustango::core::subquery::outer_ref;
    ///
    /// // Authors who have at least one book.
    /// let with_books = Book::objects()
    ///     .where_(Book::author_id.eq_expr(outer_ref("id")))
    ///     .compile()?;
    /// let authors = Author::objects()
    ///     .where_exists(with_books)
    ///     .fetch(&pool).await?;
    /// ```
    ///
    /// Sugar over `self.where_raw(subquery::exists(subquery))`.
    ///
    /// In a MySQL `update()` / `delete()`, a subquery over the target table
    /// reads it as a materialised copy (`(SELECT * FROM t)`), to avoid 1093.
    #[must_use]
    pub fn where_exists(self, subquery: SelectQuery) -> Self {
        self.where_raw(subquery::exists(subquery))
    }

    /// ANDs a
    /// `NOT EXISTS (subquery)` predicate. The inverse of
    /// [`Self::where_exists`], and the usual way to find rows in A with
    /// no related row in B.
    ///
    /// ```ignore
    /// let no_books = Book::objects()
    ///     .where_(Book::author_id.eq_expr(outer_ref("id")))
    ///     .compile()?;
    /// let empty = Author::objects()
    ///     .where_not_exists(no_books)
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn where_not_exists(self, subquery: SelectQuery) -> Self {
        self.where_raw(subquery::not_exists(subquery))
    }

    /// `<column> IN (subquery)`, with a subquery instead of a value list.
    ///
    /// `subquery` is an already-compiled [`SelectQuery`] that should
    /// project one column, matched against `column` on the outer model.
    ///
    /// ```ignore
    /// let public_cat_ids = Category::objects()
    ///     .filter("is_public", true)
    ///     .values_list_flat("id")
    ///     .compile()?;
    /// let visible = Post::objects()
    ///     .where_in_subquery("category_id", public_cat_ids)
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn where_in_subquery(self, column: &'static str, subquery: SelectQuery) -> Self {
        self.where_raw(subquery::in_subquery(column, subquery))
    }

    /// The inverse
    /// of [`Self::where_in_subquery`]; emits
    /// `<column> NOT IN (subquery)`.
    #[must_use]
    pub fn where_not_in_subquery(self, column: &'static str, subquery: SelectQuery) -> Self {
        self.where_raw(subquery::not_in_subquery(column, subquery))
    }

    /// Keep rows that have at least one related row through the
    /// relation named `name`.
    ///
    /// `name` is looked up in three relation kinds, in this order, so
    /// the same call works however the relation is declared on `T`:
    /// - **reverse-FK** — `EXISTS (SELECT 1 FROM <child> WHERE
    ///   <child_fk> = <outer>.<pk>)`.
    /// - **many-to-many** — the same `EXISTS` over the junction table.
    /// - **generic-FK** — the same `EXISTS` over the polymorphic child,
    ///   AND-ed with a content-type check so only children pointing at
    ///   *this* model match.
    ///
    /// All three emit the same way on PG, MySQL and SQLite. An unknown
    /// relation name surfaces as [`QueryError::UnknownField`] at
    /// `compile()` time.
    ///
    /// ```ignore
    /// // Authors with at least one book (reverse-FK relation "books").
    /// let with_books = Author::objects()
    ///     .where_has("books")
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn where_has(self, name: &str) -> Self {
        match Self::resolve_rel_exists(name, /*negated=*/ false) {
            Some(expr) => self.where_raw(expr),
            None => self.with_pending_error(QueryError::UnknownField {
                model: T::SCHEMA.name,
                field: name.to_string(),
            }),
        }
    }

    /// This model's primary-key column name (defaults to `"id"`). Used
    /// to correlate M2M relation subqueries back to the parent row.
    fn self_pk_column() -> &'static str {
        T::SCHEMA.primary_key().map_or("id", |f| f.column)
    }

    /// Turn a relation `name` (reverse-FK, many-to-many or generic-FK)
    /// into a correlated `[NOT ]EXISTS` predicate. Returns `None` when
    /// no relation matches, so callers can raise
    /// [`QueryError::UnknownField`]. Lookup order is reverse-FK, M2M,
    /// then GFK; names should be unique across the three.
    fn resolve_rel_exists(name: &str, negated: bool) -> Option<WhereExpr> {
        if let Some(rel) = T::reverse_relations().iter().find(|r| r.name == name) {
            return Some(if negated {
                subquery::reverse_has_not_exists(rel)
            } else {
                subquery::reverse_has_exists(rel)
            });
        }
        if let Some(m2m) = T::SCHEMA.m2m.iter().find(|m| m.name == name) {
            return Some(subquery::m2m_has_exists(
                m2m,
                Self::self_pk_column(),
                negated,
            ));
        }
        if let Some(g) = T::generic_reverse_relations()
            .iter()
            .find(|g| g.name == name)
        {
            return Some(subquery::generic_has_exists(g, T::SCHEMA, negated));
        }
        None
    }

    /// Turn a relation `name` into a correlated scalar `COUNT` [`Expr`],
    /// the left side of a comparison with a row count. Covers
    /// reverse-FK, M2M and GFK. `None` if the name is unknown.
    fn resolve_rel_count(name: &str) -> Option<Expr> {
        if let Some(rel) = T::reverse_relations().iter().find(|r| r.name == name) {
            return Some(subquery::reverse_has_count(rel));
        }
        if let Some(m2m) = T::SCHEMA.m2m.iter().find(|m| m.name == name) {
            return Some(subquery::m2m_has_aggregate(
                m2m,
                Self::self_pk_column(),
                RelAggKind::Count,
                None,
            ));
        }
        if let Some(g) = T::generic_reverse_relations()
            .iter()
            .find(|g| g.name == name)
        {
            return Some(subquery::generic_has_aggregate(
                g,
                T::SCHEMA,
                RelAggKind::Count,
                None,
            ));
        }
        None
    }

    /// The opposite of [`Self::where_has`]: keep rows that have **no**
    /// related row. Emits `NOT EXISTS (subquery)`. Same relation lookup
    /// and same errors.
    ///
    /// ```ignore
    /// // Authors with zero books.
    /// let empty = Author::objects()
    ///     .where_doesnt_have("books")
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn where_doesnt_have(self, name: &str) -> Self {
        match Self::resolve_rel_exists(name, /*negated=*/ true) {
            Some(expr) => self.where_raw(expr),
            None => self.with_pending_error(QueryError::UnknownField {
                model: T::SCHEMA.name,
                field: name.to_string(),
            }),
        }
    }

    /// Keep rows with at least one related row through the named
    /// reverse-FK relation **and** matching your inner predicate.
    ///
    /// `inner` is a compiled `SelectQuery` on the child model, usually
    /// `Child::objects().filter(...).compile()?`. Its `WHERE` is ANDed
    /// with the correlation `<child_fk_column> = <outer>.<self_pk>`,
    /// and the result is wrapped in `EXISTS (…)`.
    ///
    /// A `union` in `inner` has it in every branch.
    ///
    /// `inner.model` must be the relation's child model. A mismatch
    /// surfaces as [`QueryError::UnknownField`] at compile time.
    ///
    /// ```ignore
    /// let inner = Book::objects().filter("published", true).compile()?;
    /// let authors = Author::objects()
    ///     .where_has_filter("books", inner)
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn where_has_filter(self, name: &str, inner: SelectQuery) -> Self {
        self.where_has_filter_impl(name, inner, /*negated=*/ false)
    }

    /// The counterpart of [`Self::where_has_filter`]. Keeps rows with
    /// **no** related row
    /// matching the inner predicate, using `NOT EXISTS (…)`.
    #[must_use]
    pub fn where_doesnt_have_filter(self, name: &str, inner: SelectQuery) -> Self {
        self.where_has_filter_impl(name, inner, /*negated=*/ true)
    }

    /// Internal worker shared by [`Self::where_has_filter`] and
    /// [`Self::where_doesnt_have_filter`]. `negated = true` wraps the
    /// merged inner SELECT in `NOT EXISTS` instead of `EXISTS`.
    fn where_has_filter_impl(self, name: &str, mut inner: SelectQuery, negated: bool) -> Self {
        let rel = match T::reverse_relations().iter().find(|r| r.name == name) {
            Some(r) => r,
            None => {
                return self.with_pending_error(QueryError::UnknownField {
                    model: T::SCHEMA.name,
                    field: name.to_string(),
                });
            }
        };
        // Guard against an inner queryset built on the wrong child
        // model, which would silently produce wrong SQL. `Model::SCHEMA`
        // is a `const`, so each use site may get its own address and
        // pointer equality is unreliable. Compare by model name, which
        // is unique within the crate.
        if inner.model.name != rel.child_schema.name {
            return self.with_pending_error(QueryError::UnknownField {
                model: T::SCHEMA.name,
                field: format!(
                    "where_has_filter({name}): inner queryset model mismatch — \
                     expected `{}`, got `{}`",
                    rel.child_schema.name, inner.model.name
                ),
            });
        }
        and_every_branch(&mut inner, &rel.of_the_outer_row());
        let wrapped = if negated {
            WhereExpr::NotExists(Box::new(inner))
        } else {
            WhereExpr::Exists(Box::new(inner))
        };
        self.where_raw(wrapped)
    }

    /// Keep rows whose **count** of related rows satisfies
    /// `<count> <op> n`.
    ///
    /// Emits a correlated aggregate subquery in the WHERE clause:
    /// `(SELECT COUNT(*) FROM <child> WHERE <child_fk> =
    /// <outer>.<self_pk>) <op> n`. It runs the same on PG, MySQL and
    /// SQLite.
    ///
    /// `op` must be a comparison: [`Op::Eq`], [`Op::Ne`], [`Op::Lt`],
    /// [`Op::Lte`], [`Op::Gt`] or [`Op::Gte`]. Anything else errors at
    /// compile time. For "has at least one" or "has none", prefer
    /// [`Self::where_has`] / [`Self::where_doesnt_have`], which emit a
    /// cheaper `EXISTS`.
    ///
    /// An unknown relation name surfaces as
    /// [`QueryError::UnknownField`], as in [`Self::where_has`].
    ///
    /// ```ignore
    /// let prolific = Author::objects()
    ///     .where_has_count("books", Op::Gt, 3)
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn where_has_count(self, name: &str, op: Op, n: i64) -> Self {
        match Self::resolve_rel_count(name) {
            Some(lhs) => self.where_raw(WhereExpr::ExprCompare {
                lhs,
                op,
                rhs: Expr::Literal(SqlValue::I64(n)),
            }),
            None => self.with_pending_error(QueryError::UnknownField {
                model: T::SCHEMA.name,
                field: name.to_string(),
            }),
        }
    }

    /// Add the **count** of related rows as a `<name>_count` column.
    ///
    /// This turns the queryset into an [`AggregateBuilder`], whose rows
    /// are `Vec<HashMap<String, SqlValue>>`, like every other
    /// [`QuerySet::annotate`] path: a typed `T` has no field for the
    /// derived column. Each row carries every scalar column of `T` plus
    /// the `<name>_count` key.
    ///
    /// The count comes from a correlated subquery, not a `JOIN`, so it
    /// never double-counts and causes no N+1.
    ///
    /// An unknown relation name surfaces as
    /// [`QueryError::UnknownField`] at `compile()` time.
    ///
    /// ```ignore
    /// let rows = Author::objects()
    ///     .annotate_count("books")
    ///     .fetch(&pool).await?;
    /// // rows[0]["books_count"] => SqlValue::I64(n)
    /// ```
    #[must_use]
    pub fn annotate_count(self, name: &str) -> AggregateBuilder<T> {
        self.annotate_relation_aggregate(name, None, AggregateExpr::Count(None), "count")
    }

    /// Add `SUM(<column>)` over related rows as `<name>_sum_<column>`.
    /// `column` belongs to the
    /// **child** model and is checked at `compile()` time. See
    /// [`Self::annotate_count`] for the return shape.
    #[must_use]
    pub fn annotate_sum(self, name: &str, column: &'static str) -> AggregateBuilder<T> {
        self.annotate_relation_aggregate(name, Some(column), AggregateExpr::Sum(column), "sum")
    }

    /// Add `AVG(<column>)` over related rows as `<name>_avg_<column>`.
    /// See
    /// [`Self::annotate_sum`].
    #[must_use]
    pub fn annotate_avg(self, name: &str, column: &'static str) -> AggregateBuilder<T> {
        self.annotate_relation_aggregate(name, Some(column), AggregateExpr::Avg(column), "avg")
    }

    /// Add `MAX(<column>)` over related rows as `<name>_max_<column>`.
    /// See
    /// [`Self::annotate_sum`].
    #[must_use]
    pub fn annotate_max(self, name: &str, column: &'static str) -> AggregateBuilder<T> {
        self.annotate_relation_aggregate(name, Some(column), AggregateExpr::Max(column), "max")
    }

    /// Add `MIN(<column>)` over related rows as `<name>_min_<column>`.
    /// See
    /// [`Self::annotate_sum`].
    #[must_use]
    pub fn annotate_min(self, name: &str, column: &'static str) -> AggregateBuilder<T> {
        self.annotate_relation_aggregate(name, Some(column), AggregateExpr::Min(column), "min")
    }

    /// Add a `<name>_exists` column saying whether **any** related row
    /// exists.
    ///
    /// Emits `CASE WHEN EXISTS (…) THEN 1 ELSE 0 END`, which is cheaper
    /// than [`Self::annotate_count`] when you only need presence,
    /// because `EXISTS` stops at the first matching child row. The
    /// column decodes as `SqlValue::I64(1)` or `I64(0)` on all three
    /// backends; integer literals keep the value the same everywhere.
    /// See [`Self::annotate_count`] for the return shape.
    ///
    /// An unknown relation name surfaces as
    /// [`QueryError::UnknownField`] at `compile()` time.
    #[must_use]
    pub fn annotate_exists(self, name: &str) -> AggregateBuilder<T> {
        let mut builder = self.aggregate_by(Grouping::PerRow);
        builder.push_relation_exists(name);
        builder
    }

    /// Shared worker for the `annotate_{count,sum,avg,max,min}` family.
    /// Resolves the reverse relation, names the projected column
    /// (`<name>_count` or `<name>_<suffix>_<column>`), wraps the
    /// correlated subquery in an [`AggregateExpr::RelatedAggregate`],
    /// and stages it on a fresh [`AggregateBuilder`].
    ///
    /// Errors are held on the builder and surface from `compile()`: an
    /// unknown relation name gives [`QueryError::UnknownField`] on `T`,
    /// and a `column` that is not a child field gives the same error
    /// keyed on the child schema.
    fn annotate_relation_aggregate(
        self,
        name: &str,
        column: Option<&'static str>,
        agg: AggregateExpr,
        suffix: &str,
    ) -> AggregateBuilder<T> {
        // The resolve-and-push worker lives on `AggregateBuilder` so a
        // query can chain more than one relation aggregate. Here we
        // just open a builder and delegate.
        let mut builder = self.aggregate_by(Grouping::PerRow);
        builder.push_relation_aggregate(name, column, agg, suffix);
        builder
    }

    /// Emits
    /// `<col1> = <col2>`, comparing two columns instead of a column
    /// and a literal. For any other operator, see
    /// [`Self::where_column_op`].
    ///
    /// Both column names are checked against the schema at
    /// `compile()` time, through
    /// [`WhereExpr::ExprCompare`].
    ///
    /// ```ignore
    /// User::objects()
    ///     .where_column("first_name", "last_name")
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn where_column(self, col1: &'static str, col2: &'static str) -> Self {
        self.where_column_op(col1, Op::Eq, col2)
    }

    /// Compares
    /// two columns with an explicit operator. Use the shorter
    /// [`Self::where_column`] when the operator is `Eq`.
    ///
    /// ```ignore
    /// use rustango::core::Op;
    /// // start_date < end_date
    /// Reservation::objects()
    ///     .where_column_op("start_date", Op::Lt, "end_date")
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn where_column_op(self, col1: &'static str, op: Op, col2: &'static str) -> Self {
        use crate::core::F;
        self.where_raw(WhereExpr::ExprCompare {
            lhs: F(col1).into(),
            op,
            rhs: F(col2).into(),
        })
    }

    /// AND a raw [`WhereExpr`] into the accumulated WHERE clause. Use
    /// it when the model has no derived typed columns, so
    /// [`Self::where_`] is unavailable, and you need OR / NOT / nested
    /// predicates that the string-keyed [`Self::filter`] cannot reach.
    ///
    /// The expression is checked against `T::SCHEMA` at `compile()`
    /// time. An unknown column or a wrong-typed value returns
    /// [`QueryError::UnknownField`] or [`QueryError::TypeMismatch`],
    /// as on the typed paths.
    #[must_use]
    pub fn where_raw(mut self, expr: WhereExpr) -> Self {
        self.pending.push(PendingFilter::Expr(expr));
        self
    }

    /// Applies `f` to
    /// `self` only when `condition` is `true`, and otherwise returns
    /// `self` unchanged. It keeps a conditional filter inside the
    /// chain:
    ///
    /// ```ignore
    /// let qs = Post::objects()
    ///     .when(only_active, |qs| qs.filter("active", true))
    ///     .when(category_id.is_some(), |qs| {
    ///         qs.filter("category_id", category_id.unwrap())
    ///     });
    /// ```
    ///
    /// Equivalent to:
    ///
    /// ```ignore
    /// let mut qs = Post::objects();
    /// if only_active { qs = qs.filter("active", true); }
    /// if let Some(id) = category_id { qs = qs.filter("category_id", id); }
    /// ```
    ///
    /// The closure form keeps the chain readable when the condition is
    /// an inline expression rather than a plain `bool`.
    #[must_use]
    pub fn when<F>(self, condition: bool, f: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        if condition {
            f(self)
        } else {
            self
        }
    }

    /// The inverse
    /// of [`Self::when`]: applies `f` only when `condition` is `false`.
    /// Use it when the guard reads better stated negatively, such as
    /// `qs.unless(is_admin, |q| q.filter("public", true))`.
    #[must_use]
    pub fn unless<F>(self, condition: bool, f: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        if condition {
            self
        } else {
            f(self)
        }
    }

    /// Runs a callback against the
    /// queryset and returns it unchanged, so you can add logging,
    /// metrics or a debug print without breaking the chain:
    ///
    /// ```ignore
    /// let rows = Post::objects()
    ///     .filter("active", true)
    ///     .tap(|qs| tracing::debug!(?qs, "about to fetch"))
    ///     .fetch(&pool).await?;
    /// ```
    #[must_use]
    pub fn tap<F>(self, f: F) -> Self
    where
        F: FnOnce(&Self),
    {
        f(&self);
        self
    }

    /// Keep only rows that are NOT soft-deleted, even after
    /// [`Self::without_global_scopes`]. The default already hides them;
    /// this undoes an earlier [`Self::with_trashed`] / [`Self::only_trashed`].
    /// A no-op on a model without `#[rustango(soft_delete)]`.
    #[must_use]
    pub fn active(mut self) -> Self {
        self.trashed = Trashed::Hidden;
        self
    }

    /// Keep ONLY soft-deleted rows, for trash pages and restore flows.
    /// A no-op on a model without `#[rustango(soft_delete)]`.
    #[must_use]
    pub fn only_trashed(mut self) -> Self {
        self.trashed = Trashed::Only;
        self
    }

    /// `true` when this queryset skips the soft-deleted rows of its model.
    pub(crate) fn hides_trashed(&self) -> bool {
        self.model.soft_delete_column.is_some()
            && match self.trashed {
                Trashed::Hidden => true,
                Trashed::Scoped => {
                    !self.disable_all_global_scopes
                        && !self
                            .disabled_global_scopes
                            .contains(&GlobalScope::SOFT_DELETE)
                }
                Trashed::Included | Trashed::Only => false,
            }
    }

    /// Read soft-deleted rows too: lifts the implicit
    /// [`crate::core::GlobalScope::SOFT_DELETE`] scope, and only that one.
    #[must_use]
    pub fn with_trashed(mut self) -> Self {
        self.trashed = Trashed::Included;
        self
    }

    /// Append a typed predicate or boolean expression built with the
    /// [`Column`](crate::core::Column) API. Takes a single
    /// [`TypedFilter`](crate::core::TypedFilter) (`User::id.gt(10)`) or
    /// a composed [`TypedExpr`] (`User::id.eq(1).or(User::id.eq(2))`).
    /// Every call ANDs its argument into the WHERE clause.
    #[must_use]
    pub fn where_<E: Into<TypedExpr<T>>>(mut self, predicate: E) -> Self {
        let expr = predicate.into().into_expr();
        // Put a bare predicate in the `Resolved` slot so a simple chain
        // stays a flat AND-of-predicates, which `as_flat_and()` needs.
        match expr {
            WhereExpr::Predicate(filter) => {
                self.pending.push(PendingFilter::Resolved(filter));
            }
            other => {
                self.pending.push(PendingFilter::Expr(other));
            }
        }
        self
    }

    /// [`Self::compile`], or `None` after [`Self::none`], so counts and
    /// aggregates answer without a round trip.
    pub(crate) fn compile_unless_none(self) -> Result<Option<SelectQuery>, QueryError> {
        let none = self.is_none;
        let select = self.compile()?;
        Ok((!none).then_some(select))
    }

    /// Validate the accumulated filters against `T::SCHEMA` and lower to
    /// the dialect-neutral `SelectQuery` IR.
    ///
    /// # Errors
    /// Returns [`QueryError::UnknownField`] if a filter names a field not
    /// present on the model, [`QueryError::TypeMismatch`] if the bound
    /// value's type does not match the field's declared type, and
    /// [`QueryError::NegativeSlice`] for a negative limit or offset.
    /// [`QueryError::AfterSetOperation`] for a filter, join, `distinct` or
    /// `select_related` added after a set operation, and
    /// [`QueryError::RelatedOrderAfterSetOperation`] for an `order_by`
    /// across a relation there.
    pub fn compile(mut self) -> Result<SelectQuery, QueryError> {
        let compound = mem::replace(&mut self.compound, Ok(Vec::new()))?;
        self.refuse_late_calls()?;
        check_slice(self.model, self.head_limit, self.head_offset)?;
        check_slice(self.model, self.limit, self.offset)?;
        // Fold the schema's global scopes into the pending list, minus
        // any opt-outs, before the resolver sees it. After this the
        // resolver cannot tell a scope filter from a user filter.
        self.apply_global_scopes();
        self.apply_reverse();
        let model: &'static ModelSchema = self.model;
        // Lower relation-spanning lookups (`author__name`) into aliased
        // predicates plus their FK-chain JOINs before resolving the
        // WHERE. Those JOINs merge into the select_related set below.
        let (pending, span_joins) = lower_relation_spans(model, self.pending)?;
        let where_clause = resolve_pending(model, pending)?;
        let mut joins = lower_select_related(model, &self.select_related)?;
        let select_related: Vec<&'static str> = joins
            .iter()
            .map(|j| joins::relation_path(j.alias))
            .collect();
        // Ad-hoc joins come after the FK-driven select_related ones, so
        // column order stays stable and user joins sit next to the user
        // WHERE.
        let mut ad_hoc: Vec<&'static str> = Vec::with_capacity(self.ad_hoc_joins.len());
        for j in self.ad_hoc_joins {
            if joins.iter().any(|e| e.alias == j.alias) {
                return Err(duplicate_join_alias(j.alias));
            }
            ad_hoc.push(j.alias);
            joins.push(j);
        }
        // Skip a span JOIN whose alias is already here, so a span over
        // the same path as a select_related emits only once. An ad-hoc
        // join under that alias is another table: refuse it.
        for j in span_joins {
            merge_relation_join(&mut joins, &ad_hoc, j)?;
        }
        // Split head-branch clauses from combined-result clauses. With
        // a compound, `head_*` holds what was frozen at the first
        // set-op call and the live slots apply to the merged result.
        // Without one, the live slots are the query's own.
        let has_compound = !compound.is_empty();
        let (head_pending, head_limit, head_offset, comb_pending, comb_limit, comb_offset) =
            if has_compound {
                (
                    mem::take(&mut self.head_order_by),
                    self.head_limit,
                    self.head_offset,
                    mem::take(&mut self.order_by),
                    self.limit,
                    self.offset,
                )
            } else {
                (
                    mem::take(&mut self.order_by),
                    self.limit,
                    self.offset,
                    Vec::new(),
                    None,
                    None,
                )
            };
        // Lower the pending list to OrderItems, keeping insertion order
        // across all the `.order_by*` variants so a mixed chain emits
        // as written. `order_by` is the head (or only) ordering; the
        // combined-result ordering lowers on the next line.
        let (order_by, order_joins) = lower_order_items(model, head_pending)?;
        let (compound_order_by, comb_order_joins) = lower_order_items(model, comb_pending)?;
        if !comb_order_joins.is_empty() {
            return Err(QueryError::RelatedOrderAfterSetOperation { model: model.name });
        }
        // Merge relation-span `order_by` JOINs into the join set,
        // skipping aliases already added above.
        for j in order_joins {
            merge_relation_join(&mut joins, &ad_hoc, j)?;
        }
        // `.distinct_on(&[...])` needs its columns at the head of the
        // ORDER BY, so catch a mismatch at compile time.
        // An empty list is rejected: it would just mean `.distinct()`.
        if let Some(DistinctMode::On(names)) = &mut self.distinct {
            if names.is_empty() {
                return Err(QueryError::DistinctOnEmpty);
            }
            // Field names or columns; the writer emits columns.
            for name in names.iter_mut() {
                *name = model.resolve_column(name)?;
            }
            let cols = &*names;
            // The first `cols.len()` order_by items must be those
            // columns, in order. Only bare `OrderItem::Column` counts;
            // an expression or random cannot be a DISTINCT ON key.
            if order_by.len() < cols.len() {
                return Err(QueryError::DistinctOnOrderByMismatch {
                    distinct_on: cols.iter().map(|s| (*s).to_owned()).collect(),
                    order_by: order_by_column_names(&order_by),
                });
            }
            for (i, col) in cols.iter().enumerate() {
                let head = match &order_by[i] {
                    OrderItem::Column { column, .. } => *column,
                    _ => {
                        return Err(QueryError::DistinctOnOrderByMismatch {
                            distinct_on: cols.iter().map(|s| (*s).to_owned()).collect(),
                            order_by: order_by_column_names(&order_by),
                        });
                    }
                };
                if head != *col {
                    return Err(QueryError::DistinctOnOrderByMismatch {
                        distinct_on: cols.iter().map(|s| (*s).to_owned()).collect(),
                        order_by: order_by_column_names(&order_by),
                    });
                }
            }
        }
        // `.none()` forces an empty result with `LIMIT 0`; counts and
        // aggregates skip the query via `compile_unless_none`. The `LIMIT 0` goes
        // on the outermost slot: the combined result when a compound is
        // present, otherwise the single query.
        let (limit, compound_limit) = if self.is_none {
            if has_compound {
                (head_limit, Some(0))
            } else {
                (Some(0), comb_limit)
            }
        } else {
            (head_limit, comb_limit)
        };
        Ok(SelectQuery {
            model,
            where_clause,
            search: None,
            joins,
            subquery_joins: self.subquery_joins,
            order_by,
            limit,
            offset: head_offset,
            lock_mode: self.lock_mode,
            compound,
            projection: None,
            distinct: self.distinct,
            compound_order_by,
            compound_limit,
            compound_offset: comb_offset,
            select_related,
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        })
    }

    /// Project to `Vec<HashMap<String, SqlValue>>` — named columns
    /// only, no typed model. Returns a [`ValuesQuerySet`] whose
    /// `.fetch(&pool)` decodes rows into a `HashMap` keyed by column
    /// name.
    ///
    /// It skips the typed `Model` decode. Use it for a few fields off
    /// a wide table, or when the result feeds code that wants dynamic
    /// column access, such as templates, JSON or CSV export. For
    /// GROUP BY, use [`QuerySet::values`] instead, which promotes to
    /// [`AggregateBuilder`].
    ///
    /// Columns are checked against the schema at `.compile()` time. A
    /// typo gives [`QueryError::UnknownField`], and empty `cols` gives
    /// [`QueryError::EmptyValuesProjection`].
    ///
    /// A related column such as `"author__name"` (FK hops, then a column)
    /// is read through one LEFT JOIN per hop and keyed by that name.
    #[must_use]
    pub fn values_dict(self, cols: &[&'static str]) -> ValuesQuerySet<T> {
        ValuesQuerySet {
            qs: self,
            cols: cols.to_vec(),
        }
    }

    /// Project to `Vec<Vec<SqlValue>>`. Same as [`Self::values_dict`],
    /// but each row is an ordered `Vec<SqlValue>` matching the `cols`
    /// order instead of a `HashMap`.
    #[must_use]
    pub fn values_list(self, cols: &[&'static str]) -> ValuesListQuerySet<T> {
        ValuesListQuerySet {
            qs: self,
            cols: cols.to_vec(),
        }
    }

    /// Single-column projection, flattened. Returns a
    /// [`ValuesFlatQuerySet`] whose `.fetch::<U>(&pool)` decodes the
    /// column into `Vec<U>` through sqlx's `query_scalar`.
    ///
    /// `U` must decode from the column's SQL type on every dialect the
    /// binary targets. Usually `i64`, `i32`, `String`, `bool` or `f64`.
    #[must_use]
    pub fn values_list_flat(self, col: &'static str) -> ValuesFlatQuerySet<T> {
        ValuesFlatQuerySet { qs: self, col }
    }

    /// Project only the listed columns.
    /// Same behaviour as [`Self::values_dict`]:
    /// the SQL is `SELECT cols FROM …` and each row is a
    /// `HashMap<String, SqlValue>` keyed by column name. The separate
    /// name just reads better at the call site.
    ///
    /// Columns are checked at `.compile()` time. A typo gives
    /// [`QueryError::UnknownField`], and an empty list gives
    /// [`QueryError::EmptyValuesProjection`].
    ///
    /// You get a `HashMap` rather than a partly filled `Model`: there
    /// are no lazy-loading field descriptors, so a half-built struct
    /// would silently read as zeroed.
    #[must_use]
    pub fn only(self, cols: &[&'static str]) -> ValuesQuerySet<T> {
        self.values_dict(cols)
    }

    /// Project every scalar column EXCEPT the listed ones — the
    /// inverse of [`Self::only`]. The SELECT leaves
    /// out the named columns, which saves IO on wide tables.
    ///
    /// Same return shape as [`Self::only`].
    ///
    /// A column that does not exist on the model gives
    /// [`QueryError::UnknownField`] at `.compile()` time, as it would
    /// in `.only(...)`. An empty list returns every scalar column.
    #[must_use]
    pub fn defer(self, cols: &[&'static str]) -> ValuesQuerySet<T> {
        let model = self.model;
        let exclude: HashSet<&'static str> = cols.iter().copied().collect();
        let projection: Vec<&'static str> = model
            .scalar_fields()
            .filter(|f| !exclude.contains(f.column))
            .map(|f| f.column)
            .collect();
        // An unknown name, related ones included, fails at `compile()`.
        let unknown = cols.iter().find(|c| model.field_by_column(c).is_none());
        let qs = match unknown {
            Some(col) => self.with_pending_error(QueryError::UnknownField {
                model: model.name,
                field: (*col).to_owned(),
            }),
            None => self,
        };
        qs.values_dict(&projection)
    }

    /// Lower this queryset to a `DeleteQuery` — same WHERE clause, no projection.
    /// `limit` / `offset` / `order_by` bound it by primary key.
    ///
    /// # Errors
    /// As [`QuerySet::compile`], plus [`QueryError::BoundedDmlUnsupported`]
    /// when a limit or offset cannot be bounded,
    /// [`QueryError::SetOperationDml`] on a set operation,
    /// [`QueryError::JoinDml`] on a `join`/`join_sub`/`join_lateral` and
    /// [`QueryError::DistinctOnDml`] on a [`Self::distinct_on`].
    pub fn compile_delete(mut self) -> Result<DeleteQuery, QueryError> {
        // Fold global scopes into the WHERE, so a bulk delete honours
        // the same filters as a fetch. A `published_only` scope means
        // a wholesale delete still cannot reach unpublished rows.
        self.apply_global_scopes();
        self.apply_reverse();
        self.refuse_unwritable_shape()?;
        let model: &'static ModelSchema = self.model;
        let where_clause = resolve_pending(model, self.pending)?;
        // `.none().delete()` must delete nothing. An `IS NULL` test on
        // the NOT NULL primary key makes sure no row matches.
        let where_clause = if self.is_none {
            never_match_clause(model, where_clause)?
        } else {
            where_clause
        };
        let where_clause =
            bound_dml_where(model, where_clause, self.order_by, self.limit, self.offset)?;
        Ok(DeleteQuery {
            model,
            where_clause,
        })
    }

    /// Fill `T`'s `fields` from `source` (a `values_list` in the same
    /// order) with one `INSERT … SELECT`: the rows never reach the app.
    ///
    /// ```no_run
    /// # use rustango::query::QuerySet;
    /// # #[derive(rustango::Model)]
    /// # #[rustango(table = "product")]
    /// # pub struct Product { #[rustango(primary_key)] pub id: i64, pub stock: i32 }
    /// # #[derive(rustango::Model)]
    /// # #[rustango(table = "restock")]
    /// # pub struct Restock { #[rustango(primary_key)] pub id: i64 }
    /// # async fn run(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
    /// let src = Product::objects().filter("stock", 0).values_list(&["id"]).compile()?;
    /// let n = QuerySet::<Restock>::insert_from(&["id"], src).execute(pool).await?;
    /// # let _ = n; Ok(()) }
    /// # fn main() {}
    /// ```
    #[must_use]
    pub fn insert_from(fields: &[&'static str], source: SelectQuery) -> InsertFrom<T> {
        InsertFrom {
            fields: fields.to_vec(),
            source,
            model: PhantomData,
        }
    }

    /// Start an `UpdateBuilder` carrying this queryset's filters as the WHERE clause.
    #[must_use]
    pub fn update(self) -> UpdateBuilder<T> {
        UpdateBuilder {
            qs: self,
            set: Vec::new(),
        }
    }

    /// Start an [`AggregateBuilder`] carrying this queryset's filters as the
    /// WHERE clause. Chain `.group_by`, `.annotate`, `.having`, `.order_by`,
    /// `.limit`, `.offset` then call `.compile()` to get an [`AggregateQuery`].
    ///
    /// An `order_by` set before this sorts the result, unless the builder has
    /// one of its own. A column the result does not hold is
    /// [`QueryError::OrderNotInResult`], but not after a `limit` or `offset`,
    /// where it chose the rows.
    ///
    /// With no `.values()` or `.group_by()` it emits no GROUP BY, so the
    /// aggregates sum up the whole queryset in one row.
    #[must_use]
    pub fn aggregate(self) -> AggregateBuilder<T> {
        self.aggregate_by(Grouping::Whole)
    }

    fn aggregate_by(self, grouping: Grouping) -> AggregateBuilder<T> {
        AggregateBuilder {
            qs: self,
            group_by: Vec::new(),
            group_by_exprs: Vec::new(),
            aggregates: Vec::new(),
            aliases: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            deferred_error: None,
            grouping,
        }
    }

    /// Group by the named columns.
    ///
    /// Switches the queryset into aggregate mode and records the
    /// projection columns. Followed by `.annotate("alias", aggregate)`,
    /// it emits `SELECT cols, AGGR(...) FROM t GROUP BY cols`; the
    /// GROUP BY comes from the values list.
    ///
    /// This is **shape 2** in the cheat-sheet on [`Self::annotate`].
    /// The same IR gives equivalent SQL on Postgres, MySQL and SQLite.
    ///
    /// ```ignore
    /// // "Posts per author".
    /// Post::objects()
    ///     .values(&["author_id"])
    ///     .annotate("n", count_all().into())
    ///     .compile()?;
    /// // → SELECT "author_id", COUNT(*) AS "n" FROM "post" GROUP BY "author_id"
    /// ```
    ///
    /// Filtering by an `.annotate()` alias routes to `HAVING`; filtering
    /// by a model column routes to `WHERE`:
    ///
    /// ```ignore
    /// // Authors with > 5 published posts.
    /// Post::objects()
    ///     .values(&["author_id"])
    ///     .annotate("n", count_all().into())
    ///     .filter("status", Op::Eq, "published") // → WHERE
    ///     .filter("n", Op::Gt, 5_i64)            // → HAVING
    ///     .compile()?;
    /// ```
    ///
    /// Calling `.values()` without a subsequent aggregating `.annotate(...)`
    /// is **shape 1** — a pure projection, with no GROUP BY emitted.
    #[must_use]
    pub fn values(self, columns: &[&'static str]) -> AggregateBuilder<T> {
        self.aggregate_by(Grouping::Values(columns.to_vec()))
    }

    /// Add a derived column without calling `.aggregate()`.
    ///
    /// Promotes to an [`AggregateBuilder`]. If the annotation
    /// aggregates rows (`Count`, `Sum`, `Avg`, …) and you did not call
    /// `.values()`, `compile()` fills GROUP BY with every
    /// non-aggregate scalar column. This is **shape 3**: each row plus
    /// a derived aggregate over its children.
    ///
    /// ```ignore
    /// // "Each author + their post count" — every column of `Author`
    /// // ends up in the SELECT list AND in GROUP BY.
    /// Author::objects()
    ///     .annotate("post_count", count_all().into())
    ///     .compile()?;
    /// ```
    ///
    /// # Projection cheat-sheet
    ///
    /// | Shape | Call site                                | GROUP BY        |
    /// |-------|------------------------------------------|-----------------|
    /// | 1     | `.values_dict(&[cols])`                  | (none)          |
    /// | 2     | `.values(&[cols]).annotate(alias, agg)`  | the values cols |
    /// | 3     | `.annotate(alias, agg)` (alone)          | every scalar    |
    /// | 4     | `.aggregate().annotate(alias, agg)`      | (none), one row |
    #[must_use]
    pub fn annotate(self, alias: &'static str, expr: AggregateExpr) -> AggregateBuilder<T> {
        self.aggregate_by(Grouping::PerRow).annotate(alias, expr)
    }

    /// Project a correlated scalar subquery under `alias`, promoting to
    /// an [`AggregateBuilder`].
    /// Shorthand for [`Self::annotate`] with
    /// [`crate::core::subquery::scalar_subquery`]. `inner` must return
    /// one column and at most one row. Correlate it with
    /// [`crate::core::subquery::outer_ref`].
    #[must_use]
    pub fn annotate_subquery(self, alias: &'static str, inner: SelectQuery) -> AggregateBuilder<T> {
        self.aggregate_by(Grouping::PerRow)
            .annotate(alias, subquery::scalar_subquery(inner))
    }
}

/// `INSERT INTO T (fields) SELECT …`, built by [`QuerySet::insert_from`].
pub struct InsertFrom<T: Model> {
    fields: Vec<&'static str>,
    source: SelectQuery,
    model: PhantomData<fn() -> T>,
}

impl<T: Model> InsertFrom<T> {
    /// Resolve the target fields to `T`'s columns.
    ///
    /// # Errors
    /// [`QueryError::UnknownField`] for a field `T` does not have.
    pub fn compile(self) -> Result<InsertSelectQuery, QueryError> {
        let columns =
            self.fields
                .iter()
                .map(|name| {
                    T::SCHEMA.field(name).map(|f| f.column).ok_or_else(|| {
                        QueryError::UnknownField {
                            model: T::SCHEMA.name,
                            field: (*name).to_owned(),
                        }
                    })
                })
                .collect::<Result<_, _>>()?;
        Ok(InsertSelectQuery {
            model: T::SCHEMA,
            columns,
            source: self.source,
        })
    }
}

/// Accumulates `SET column = value` assignments, then compiles to an `UpdateQuery`.
///
/// Constructed via [`QuerySet::update`]. The queryset's filters become the
/// WHERE clause; an empty queryset produces an unfiltered update affecting
/// every row.
pub struct UpdateBuilder<T: Model> {
    qs: QuerySet<T>,
    set: Vec<PendingAssignment>,
}

enum PendingAssignment {
    Raw(RawAssignment),
    /// `field = <Expr>` — staging for the `F()` SET path. Resolved at
    /// `compile()` time so the field name validates against the schema.
    RawExpr(RawExprAssignment),
    Resolved(Assignment),
}

impl<T: Model> UpdateBuilder<T> {
    /// Append a `SET field = value` assignment. Last write wins for repeated fields.
    #[must_use]
    pub fn set(mut self, field: impl Into<String>, value: impl Into<SqlValue>) -> Self {
        self.set.push(PendingAssignment::Raw(RawAssignment {
            field: field.into(),
            value: value.into(),
        }));
        self
    }

    /// Append a typed `SET` from a [`Column`](crate::core::Column):
    /// `Post::status.set("archived")` or
    /// `Post::views.set_expr(Post::views.f() + 1)`. Another model's
    /// assignment does not compile.
    #[must_use]
    pub fn set_typed(mut self, assignment: TypedAssignment<T>) -> Self {
        self.set
            .push(PendingAssignment::Resolved(assignment.into_assignment()));
        self
    }

    /// Append a `SET field = <expression>` — the relaxed form, with the
    /// field named by string. The strict form is
    /// `.set_typed(Post::views.set_expr(Post::views.f() + 1))`.
    ///
    /// ```ignore
    /// // Atomic counter increment, no read-modify-write race:
    /// Post::objects()
    ///     .where_(Post::id.eq(7))
    ///     .update()
    ///     .set_expr("views", F("views") + 1)
    ///     .execute(&pool).await?;
    /// ```
    ///
    /// Accepts an [`F`](crate::core::F), a literal, an arithmetic tree,
    /// or a column of `T`; see [`IntoModelExpr`](crate::core::IntoModelExpr).
    #[must_use]
    pub fn set_expr(mut self, field: impl Into<String>, expr: impl IntoModelExpr<T>) -> Self {
        self.set.push(PendingAssignment::RawExpr(RawExprAssignment {
            field: field.into(),
            value: expr.into_model_expr(),
        }));
        self
    }

    /// Validate against `T::SCHEMA` and lower to an `UpdateQuery`.
    ///
    /// # Errors
    /// Returns [`QueryError::UnknownField`] if any `set` or filter names an
    /// unknown field, [`QueryError::TypeMismatch`] if any bound value's
    /// type doesn't match the field's declared type, and
    /// [`QueryError::BoundedDmlUnsupported`] if the queryset's limit or
    /// offset cannot be bounded by primary key,
    /// [`QueryError::SetOperationDml`] on a set operation,
    /// [`QueryError::JoinDml`] on a `join`/`join_sub`/`join_lateral`, or
    /// [`QueryError::DistinctOnDml`] on a `distinct_on`.
    pub fn compile(mut self) -> Result<UpdateQuery, QueryError> {
        // As on the SELECT and DELETE paths: an `.update().set(...)`
        // must not escape the model's global scopes.
        self.qs.apply_global_scopes();
        self.qs.apply_reverse();
        self.qs.refuse_unwritable_shape()?;
        let model: &'static ModelSchema = T::SCHEMA;

        let mut assignments = self
            .set
            .into_iter()
            .map(|p| match p {
                PendingAssignment::Raw(raw) => resolve_assignment(model, raw),
                PendingAssignment::RawExpr(raw) => resolve_assignment_expr(model, raw),
                PendingAssignment::Resolved(assignment) => Ok(assignment),
            })
            .collect::<Result<Vec<_>, _>>()?;
        // Last write wins: Postgres refuses two assignments to one column.
        let mut seen = HashSet::new();
        assignments.reverse();
        assignments.retain(|a| seen.insert(a.column));
        assignments.reverse();

        let where_clause = resolve_pending(model, self.qs.pending)?;
        // `.none().update().set(...)` affects nothing, for the same
        // reason `.none().delete()` does.
        let where_clause = if self.qs.is_none {
            never_match_clause(model, where_clause)?
        } else {
            where_clause
        };
        let where_clause = bound_dml_where(
            model,
            where_clause,
            self.qs.order_by,
            self.qs.limit,
            self.qs.offset,
        )?;

        Ok(UpdateQuery {
            model,
            set: assignments,
            where_clause,
            table_lock_wait: None,
        })
    }
}

/// Render the column-only view of an `order_by` list for the
/// `DistinctOnOrderByMismatch` error. `Expr` and `Random` entries
/// render as `<expr>` and `RANDOM`, so the message still shows where
/// the mismatch starts.
fn order_by_column_names(order_by: &[OrderItem]) -> Vec<String> {
    order_by
        .iter()
        .map(|item| match item {
            OrderItem::Column { column, .. } => (*column).to_owned(),
            OrderItem::Expr { .. } => "<expr>".to_owned(),
            OrderItem::Random => "RANDOM".to_owned(),
        })
        .collect()
}

/// Lower the pending order-by list to `Vec<OrderItem>` at `compile()`
/// time. `Field` entries resolve their name against the model schema.
/// `Expr` entries pass through as they are, so a typo inside an
/// expression surfaces as a database error, like `set_expr`.
fn lower_order_items(
    model: &'static ModelSchema,
    items: Vec<PendingOrderItem>,
) -> Result<(Vec<OrderItem>, Vec<Join>), QueryError> {
    let mut out = Vec::with_capacity(items.len());
    let mut joins: Vec<Join> = Vec::new();
    for item in items {
        match item {
            PendingOrderItem::Field { name, desc, nulls } => match model.field(&name) {
                Some(field) => {
                    out.push(OrderItem::column_with_nulls(field.column, desc, nulls));
                }
                // Relation span, such as `order_by("author__name")`:
                // resolve the FK chain into LEFT JOINs plus an aliased
                // ORDER BY term, reusing the `filter()` walk. `order_by`
                // has no lookup suffixes, so anything after the terminal
                // column makes the key invalid.
                None if name.contains("__") => {
                    let segs: Vec<&str> = name.split("__").collect();
                    let (jns, prev_alias, current, term_i) = resolve_span_chain(model, &name)?;
                    if term_i + 1 < segs.len() {
                        return Err(QueryError::UnknownField {
                            model: current.name,
                            field: name.clone(),
                        });
                    }
                    let term_field =
                        current
                            .field(segs[term_i])
                            .ok_or_else(|| QueryError::UnknownField {
                                model: current.name,
                                field: segs[term_i].to_owned(),
                            })?;
                    // Dedupe by alias, so a path already joined by
                    // `select_related` or a filter span emits once.
                    // `compile()` dedupes again against the full set.
                    for j in jns {
                        if !joins.iter().any(|e| e.alias == j.alias) {
                            joins.push(j);
                        }
                    }
                    out.push(OrderItem::expr_with_nulls(
                        Expr::AliasedColumn {
                            alias: prev_alias,
                            column: term_field.column,
                        },
                        desc,
                        nulls,
                    ));
                }
                None => {
                    return Err(QueryError::UnknownField {
                        model: model.name,
                        field: name,
                    })
                }
            },
            PendingOrderItem::Expr { expr, desc, nulls } => {
                out.push(OrderItem::expr_with_nulls(expr, desc, nulls));
            }
            PendingOrderItem::Random => {
                out.push(OrderItem::random());
            }
        }
    }
    Ok((out, joins))
}

/// Convert `select_related` field names into `Join`s.
///
/// **Single hop**, such as `"author"`: look up the field on `model`,
/// check it is a `Relation::Fk` or `Relation::O2O`, find the target
/// schema in inventory, and build a LEFT `Join` projecting all the
/// target's columns.
///
/// **Multi-hop**, such as `"author__profile__country"`: split on `__`
/// and resolve each hop against the previous hop's target schema. Each
/// hop uses the previous join's alias on the left of its `ON`
/// predicate, so the FK chain stitches together in SQL. The join alias
/// is the full dotted path, which stays unique even when two roots
/// share a tail name.
///
/// Any hop that does not resolve returns `SelectRelatedInvalid` naming
/// its position in the chain.
/// Why an FK hop cannot reach temp table `to`: temp models are never
/// registered, so only an explicit `join(Join)` reaches them.
fn temp_fk_target(to: &str) -> String {
    format!("`{to}` is a temporary table, which a lookup cannot follow; join it with `join(Join)`")
}

pub(crate) fn lower_select_related(
    model: &'static ModelSchema,
    names: &[String],
) -> Result<Vec<Join>, QueryError> {
    let mut out: Vec<Join> = Vec::with_capacity(names.len());
    for name in names {
        // Walk each `__`-separated hop. `current` tracks the schema
        // we look up the next hop's FK on; `prev_alias` tracks the
        // alias the next hop's ON predicate joins against on the
        // LHS. For the first hop, that LHS is the main table.
        let hops: Vec<&str> = name.split("__").collect();
        if hops.iter().any(|h| h.is_empty()) {
            return Err(QueryError::SelectRelatedInvalid {
                model: model.name,
                field: name.clone(),
                reason: format!(
                    "empty hop in chain `{name}` (use `field` or `field__nested`, not `field____nested`)"
                ),
            });
        }
        let mut current: &'static ModelSchema = model;
        let mut prev_alias: &'static str = model.table;
        let mut prev_alias_owned: String = String::new();
        for (depth, hop) in hops.iter().enumerate() {
            let field = current
                .field(hop)
                .ok_or_else(|| QueryError::SelectRelatedInvalid {
                    model: current.name,
                    field: name.clone(),
                    reason: format!(
                        "no field `{hop}` on `{}` (hop {} of chain `{name}`)",
                        current.name,
                        depth + 1
                    ),
                })?;
            let (to, on) = match field.relation {
                Some(Relation::Fk { to, on }) | Some(Relation::O2O { to, on }) => (to, on),
                _ => {
                    return Err(QueryError::SelectRelatedInvalid {
                        model: current.name,
                        field: name.clone(),
                        reason: format!(
                            "`{hop}` on `{}` is not a `ForeignKey<T>` field (hop {} of chain `{name}`)",
                            current.name,
                            depth + 1
                        ),
                    });
                }
            };
            let target = ModelEntry::for_table(to)
                .map(|e| e.schema)
                .ok_or_else(|| QueryError::SelectRelatedInvalid {
                    model: current.name,
                    field: name.clone(),
                    reason: if crate::core::is_temp_table_name(to) {
                        format!("{} (hop {} of chain `{name}`)", temp_fk_target(to), depth + 1)
                    } else {
                        format!(
                            "target table `{to}` is not registered (hop {} of chain `{name}` — is `{}`'s `#[derive(Model)]` linked into the binary?)",
                            depth + 1,
                            current.name
                        )
                    },
                })?;
            // Per-hop alias: the dotted path up to this hop. A single
            // hop is just `field.name`; a chain accumulates `author`,
            // `author__profile`, `author__profile__country`.
            //
            // The writer needs `&'static str`: the first hop has the
            // schema's field name, deeper ones are interned.
            if depth > 0 {
                prev_alias_owned.push_str("__");
            }
            prev_alias_owned.push_str(hop);
            let alias = relation_alias(model, field, &prev_alias_owned)?;
            // A hop shared with an earlier name is already joined.
            if out.iter().any(|j| j.alias == alias) {
                current = target;
                prev_alias = alias;
                continue;
            }
            let project: Vec<&'static str> = target.scalar_fields().map(|f| f.column).collect();
            out.push(Join {
                target,
                alias,
                kind: JoinKind::Left,
                on: WhereExpr::ExprCompare {
                    lhs: Expr::AliasedColumn {
                        alias: prev_alias,
                        column: field.column,
                    },
                    op: Op::Eq,
                    rhs: Expr::AliasedColumn { alias, column: on },
                },
                project,
            });
            // Advance the chain for the next hop.
            current = target;
            prev_alias = alias;
        }
    }
    Ok(out)
}

/// Result of [`parse_lookup`]: a plain field/op/value triple, a
/// date-transform wrapper the resolver re-renders as
/// `EXTRACT(…) <op> ?`, or a relation span for the resolver to walk.
enum ParsedLookup {
    Raw {
        field: String,
        op: Op,
        value: SqlValue,
    },
    DateTransform {
        field: String,
        transform: ScalarFn,
        op: Op,
        value: SqlValue,
    },
    /// Relation-spanning lookup such as `author__name` or
    /// `author__profile__bio__icontains`: one or more FK hops before
    /// the terminal column, with an optional lookup suffix.
    /// `parse_lookup` cannot tell an FK hop from a scalar field, so it
    /// defers the whole key here. `resolve_span` walks it against the
    /// schema and builds the JOINs and the aliased predicate, or
    /// reports the original `UnknownLookup` if no FK chain matches.
    RelationSpan { raw_key: String, value: SqlValue },
}

/// Map a date-transform suffix token to its scalar fn. `None` means
/// the token is not a date transform, so the caller falls through to
/// the comparison-suffix table.
pub(crate) fn date_transform_fn(token: &str) -> Option<ScalarFn> {
    match token {
        "year" => Some(ScalarFn::ExtractYear),
        "month" => Some(ScalarFn::ExtractMonth),
        "day" => Some(ScalarFn::ExtractDay),
        "hour" => Some(ScalarFn::ExtractHour),
        "minute" => Some(ScalarFn::ExtractMinute),
        "second" => Some(ScalarFn::ExtractSecond),
        "quarter" => Some(ScalarFn::ExtractQuarter),
        "week" => Some(ScalarFn::ExtractWeek),
        "week_day" => Some(ScalarFn::ExtractWeekDay),
        "date" => Some(ScalarFn::TruncDate),
        _ => None,
    }
}

/// Map a trailing comparison suffix (`gte`, `lt`, …) to an `Op` for
/// date-transform lookups. This is a small subset of the full lookup
/// grammar on purpose: LIKE, IN, IS NULL and regex make no sense on an
/// extracted integer or date.
pub(crate) fn date_compare_op(suffix: &str) -> Option<Op> {
    match suffix {
        "exact" => Some(Op::Eq),
        "ne" => Some(Op::Ne),
        "gt" => Some(Op::Gt),
        "gte" => Some(Op::Gte),
        "lt" => Some(Op::Lt),
        "lte" => Some(Op::Lte),
        _ => None,
    }
}

/// Whether `seg` starts a lookup suffix (`isnull`, `gt`, `year`, …), read
/// from [`parse_lookup`]'s own table. A wrong-shaped probe value still counts.
pub(crate) fn is_lookup_suffix(seg: &str) -> bool {
    !matches!(
        parse_lookup(&format!("f__{seg}"), SqlValue::Null),
        Ok(ParsedLookup::RelationSpan { .. })
    )
}

/// Parse a `"field"` or `"field__suffix"` key and its
/// value into a [`ParsedLookup`]. The suffix table lives on
/// [`QuerySet::filter`].
///
/// An unknown `__suffix` gives [`QueryError::UnknownLookup`]. A wrong
/// value shape for `__in`, `__isnull`, `__between` or `__range` gives
/// [`QueryError::InvalidLookupValue`].
fn parse_lookup(key: &str, value: SqlValue) -> Result<ParsedLookup, QueryError> {
    // Bare field (no `__`) → exact match.
    let Some(split_at) = key.find("__") else {
        return Ok(ParsedLookup::Raw {
            field: key.to_owned(),
            op: Op::Eq,
            value,
        });
    };
    let field = key[..split_at].to_owned();
    let suffix = &key[split_at + 2..];

    // Date-transform suffixes: `__year`, `__year__gte`, `__date` and
    // so on. Split the suffix into a transform token and an optional
    // trailing comparison. If the token is not a date transform, fall
    // through to the comparison-suffix table.
    let (transform_token, trailing) = match suffix.find("__") {
        Some(at) => (&suffix[..at], Some(&suffix[at + 2..])),
        None => (suffix, None),
    };
    if let Some(transform) = date_transform_fn(transform_token) {
        let op = match trailing {
            None => Op::Eq,
            Some(t) => date_compare_op(t).ok_or_else(|| QueryError::UnknownLookup {
                field: field.clone(),
                suffix: suffix.to_owned(),
            })?,
        };
        return Ok(ParsedLookup::DateTransform {
            field,
            transform,
            op,
            value,
        });
    }

    let pair = |field: String, op: Op, value: SqlValue| ParsedLookup::Raw { field, op, value };
    match suffix {
        "exact" => Ok(pair(field, Op::Eq, value)),
        "ne" => Ok(pair(field, Op::Ne, value)),
        "gt" => Ok(pair(field, Op::Gt, value)),
        "gte" => Ok(pair(field, Op::Gte, value)),
        "lt" => Ok(pair(field, Op::Lt, value)),
        "lte" => Ok(pair(field, Op::Lte, value)),
        "iexact" => {
            // Case-insensitive equality, not a pattern. Escape the
            // value so `%` and `_` match themselves; otherwise
            // `email__iexact` with a `%` would match every row.
            let v = wrap_like(&value, "", "", &field, suffix)?;
            Ok(pair(field, Op::ILikeEscaped, v))
        }
        // A JSON value is a containment test, as `Column::contains` on a JSON column.
        "contains" if matches!(value, SqlValue::Json(_)) => {
            Ok(pair(field, Op::JsonContains, value))
        }
        "contains" => {
            let v = wrap_like(&value, "%", "%", &field, suffix)?;
            Ok(pair(field, Op::LikeEscaped, v))
        }
        "icontains" => {
            let v = wrap_like(&value, "%", "%", &field, suffix)?;
            Ok(pair(field, Op::ILikeEscaped, v))
        }
        "startswith" => {
            let v = wrap_like(&value, "", "%", &field, suffix)?;
            Ok(pair(field, Op::LikeEscaped, v))
        }
        "istartswith" => {
            let v = wrap_like(&value, "", "%", &field, suffix)?;
            Ok(pair(field, Op::ILikeEscaped, v))
        }
        "endswith" => {
            let v = wrap_like(&value, "%", "", &field, suffix)?;
            Ok(pair(field, Op::LikeEscaped, v))
        }
        "iendswith" => {
            let v = wrap_like(&value, "%", "", &field, suffix)?;
            Ok(pair(field, Op::ILikeEscaped, v))
        }
        // Raw LIKE / ILIKE / NOT LIKE / NOT ILIKE. Unlike
        // `__contains` and friends, the value is bound as given, so
        // the caller places `%` and `_`. Use it for patterns the
        // auto-wrapping suffixes cannot express, like `'%foo%bar%'`.
        "like" | "ilike" | "not_like" | "not_ilike" => {
            if !matches!(value, SqlValue::String(_)) {
                return Err(QueryError::InvalidLookupValue {
                    field,
                    suffix: suffix.to_owned(),
                    expected: "SqlValue::String(<LIKE pattern>)",
                    actual: sql_value_shape_name(&value),
                });
            }
            let op = match suffix {
                "like" => Op::Like,
                "ilike" => Op::ILike,
                "not_like" => Op::NotLike,
                "not_ilike" => Op::NotILike,
                _ => unreachable!(),
            };
            Ok(pair(field, op, value))
        }
        "in" | "not_in" => {
            if !matches!(value, SqlValue::List(_)) {
                return Err(QueryError::InvalidLookupValue {
                    field,
                    suffix: suffix.to_owned(),
                    expected: "SqlValue::List(...)",
                    actual: sql_value_shape_name(&value),
                });
            }
            let op = if suffix == "not_in" {
                Op::NotIn
            } else {
                Op::In
            };
            Ok(pair(field, op, value))
        }
        "isnull" => {
            if !matches!(value, SqlValue::Bool(_)) {
                return Err(QueryError::InvalidLookupValue {
                    field,
                    suffix: suffix.to_owned(),
                    expected: "SqlValue::Bool(true|false)",
                    actual: sql_value_shape_name(&value),
                });
            }
            Ok(pair(field, Op::IsNull, value))
        }
        "between" | "range" | "not_between" | "not_range" => {
            match &value {
                SqlValue::List(items) if items.len() == 2 => {}
                SqlValue::List(_) => {
                    return Err(QueryError::InvalidLookupValue {
                        field,
                        suffix: suffix.to_owned(),
                        expected: "SqlValue::List with exactly 2 elements [lo, hi]",
                        actual: "SqlValue::List with wrong arity",
                    });
                }
                other => {
                    return Err(QueryError::InvalidLookupValue {
                        field,
                        suffix: suffix.to_owned(),
                        expected: "SqlValue::List([lo, hi])",
                        actual: sql_value_shape_name(other),
                    });
                }
            }
            // `__not_between` / `__not_range` flip it to `NOT BETWEEN`.
            let op = if matches!(suffix, "not_between" | "not_range") {
                Op::NotBetween
            } else {
                Op::Between
            };
            Ok(pair(field, op, value))
        }
        "regex" | "iregex" => {
            if !matches!(value, SqlValue::String(_)) {
                return Err(QueryError::InvalidLookupValue {
                    field,
                    suffix: suffix.to_owned(),
                    expected: "SqlValue::String(<regex pattern>)",
                    actual: sql_value_shape_name(&value),
                });
            }
            let op = if suffix == "regex" {
                Op::Regex
            } else {
                Op::IRegex
            };
            Ok(pair(field, op, value))
        }
        "trigram_similar" | "trigram_word_similar" => {
            if !matches!(value, SqlValue::String(_)) {
                return Err(QueryError::InvalidLookupValue {
                    field,
                    suffix: suffix.to_owned(),
                    expected: "SqlValue::String(<trigram pattern>)",
                    actual: sql_value_shape_name(&value),
                });
            }
            let op = if suffix == "trigram_similar" {
                Op::TrigramSimilar
            } else {
                Op::TrigramWordSimilar
            };
            Ok(pair(field, op, value))
        }
        "search" => {
            if !matches!(value, SqlValue::String(_)) {
                return Err(QueryError::InvalidLookupValue {
                    field,
                    suffix: suffix.to_owned(),
                    expected: "SqlValue::String(<search query>)",
                    actual: sql_value_shape_name(&value),
                });
            }
            Ok(pair(field, Op::Search, value))
        }
        // The array operators get explicit `__array_*` suffixes: the
        // parser has no field type to dispatch on, so a bare
        // `__contains` would collide with the text one. Prefer
        // the typed `Column::array_*` methods where you can.
        "range_contains"
        | "range_contained_by"
        | "range_overlap"
        | "range_strictly_left"
        | "range_strictly_right"
        | "range_adjacent" => {
            // PG range operators. The value is a range literal string
            // such as `"[1, 10)"`, which PG casts to the column's
            // range type. A plain `SqlValue::String` is wrapped into a
            // `RangeLiteral`; a `RangeLiteral` from the typed helpers
            // is taken as is. Both emit the same SQL.
            let literal = match value {
                SqlValue::String(s) => s,
                SqlValue::RangeLiteral(s) => s,
                other => {
                    return Err(QueryError::InvalidLookupValue {
                        field,
                        suffix: suffix.to_owned(),
                        expected: "SqlValue::String(<PG range literal>) — e.g. \"[1, 10)\"",
                        actual: sql_value_shape_name(&other),
                    });
                }
            };
            let op = match suffix {
                "range_contains" => Op::RangeContains,
                "range_contained_by" => Op::RangeContainedBy,
                "range_overlap" => Op::RangeOverlap,
                "range_strictly_left" => Op::RangeStrictlyLeft,
                "range_strictly_right" => Op::RangeStrictlyRight,
                "range_adjacent" => Op::RangeAdjacent,
                _ => unreachable!(),
            };
            Ok(pair(field, op, SqlValue::RangeLiteral(literal)))
        }
        "array_contains" | "array_contained_by" | "array_overlap" => {
            // The value must be a list of elements. Promote
            // `SqlValue::List` to `SqlValue::Array` so the writer
            // binds it as one PG array parameter.
            let SqlValue::List(elems) = value else {
                return Err(QueryError::InvalidLookupValue {
                    field,
                    suffix: suffix.to_owned(),
                    expected: "SqlValue::List(<elements>) — typed homogeneous array",
                    actual: sql_value_shape_name(&value),
                });
            };
            let op = match suffix {
                "array_contains" => Op::ArrayContains,
                "array_contained_by" => Op::ArrayContainedBy,
                "array_overlap" => Op::ArrayOverlap,
                _ => unreachable!(),
            };
            Ok(pair(field, op, SqlValue::Array(elems)))
        }
        // Unknown suffix — but the key may be a relation span such as
        // `author__name__icontains`. There is no schema here to tell,
        // so defer the whole key to the resolver. It walks the FK
        // chain, and if the first segment is not an FK (a real typo
        // like `pages__bogus`) it raises `UnknownLookup`.
        _ => Ok(ParsedLookup::RelationSpan {
            raw_key: key.to_owned(),
            value,
        }),
    }
}

/// Wrap a `SqlValue::String` with leading and trailing wildcards for
/// `__contains` / `__startswith` / `__endswith` and their `i*` forms.
///
/// A non-string value is rejected with
/// [`QueryError::InvalidLookupValue`]: LIKE needs text.
fn wrap_like(
    value: &SqlValue,
    prefix: &str,
    suffix_char: &str,
    field: &str,
    suffix: &str,
) -> Result<SqlValue, QueryError> {
    let s = match value {
        SqlValue::String(s) => s,
        other => {
            return Err(QueryError::InvalidLookupValue {
                field: field.to_owned(),
                suffix: suffix.to_owned(),
                expected: "SqlValue::String(...)",
                actual: sql_value_shape_name(other),
            });
        }
    };
    // Escape LIKE metacharacters in the user value so `%` and `_`
    // match literally. The wrapping wildcards go on after escaping, so
    // they keep their pattern meaning. The result is only correct
    // under `ESCAPE '!'`, so every caller pairs it with
    // `Op::LikeEscaped` or `Op::ILikeEscaped`.
    let escaped = crate::core::escape_like(s);
    Ok(SqlValue::String(format!("{prefix}{escaped}{suffix_char}")))
}

/// Readable shape name for an `SqlValue`, used in
/// [`QueryError::InvalidLookupValue`] messages.
fn sql_value_shape_name(v: &SqlValue) -> &'static str {
    match v {
        SqlValue::Null => "SqlValue::Null",
        SqlValue::I16(_) => "SqlValue::I16",
        SqlValue::I32(_) => "SqlValue::I32",
        SqlValue::I64(_) => "SqlValue::I64",
        SqlValue::F32(_) => "SqlValue::F32",
        SqlValue::F64(_) => "SqlValue::F64",
        SqlValue::Bool(_) => "SqlValue::Bool",
        SqlValue::String(_) => "SqlValue::String",
        SqlValue::List(_) => "SqlValue::List",
        _ => "SqlValue::<other>",
    }
}

/// Add an always-false predicate to `base` so the surrounding UPDATE
/// or DELETE matches no row.
///
/// It uses `<primary_key> IS NULL`. Every model declares a NOT NULL
/// primary key, so that can never be true, on any backend. A `1 = 0`
/// literal would need a raw-SQL escape hatch the IR does not expose,
/// while `IS NULL` reuses the existing `Op::IsNull` path.
fn never_match_clause(
    model: &'static ModelSchema,
    base: WhereExpr,
) -> Result<WhereExpr, QueryError> {
    let pk = model
        .primary_key()
        .ok_or_else(|| QueryError::UnknownField {
            model: model.name,
            field: "<primary_key>".to_owned(),
        })?;
    let never = WhereExpr::Predicate(Filter {
        column: pk.column,
        op: Op::IsNull,
        value: SqlValue::Bool(true),
    });
    Ok(match base {
        // An empty `And` collapses to the never-match predicate alone,
        // which keeps the emitted WHERE to a single column reference.
        WhereExpr::And(nodes) if nodes.is_empty() => never,
        WhereExpr::And(mut nodes) => {
            nodes.push(never);
            WhereExpr::And(nodes)
        }
        other => WhereExpr::And(vec![other, never]),
    })
}

/// Refuse a negative limit or offset: SQLite reads it as "none", PG and
/// MySQL fail at run time.
fn check_slice(
    model: &'static ModelSchema,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<(), QueryError> {
    for (clause, n) in [("limit", limit), ("offset", offset)] {
        if let Some(value) = n.filter(|n| *n < 0) {
            return Err(QueryError::NegativeSlice {
                model: model.name,
                clause,
                value,
            });
        }
    }
    Ok(())
}

/// Bound an UPDATE/DELETE: `<where> AND pk IN (SELECT pk … ORDER BY …, pk LIMIT … OFFSET …)`.
/// The outer `<where>` stays so a row changed by a concurrent writer is not claimed.
/// Without a limit or offset the order cannot change the row set, so it is left out.
fn bound_dml_where(
    model: &'static ModelSchema,
    where_clause: WhereExpr,
    order_by: Vec<PendingOrderItem>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<WhereExpr, QueryError> {
    if limit.is_none() && offset.is_none() {
        return Ok(where_clause);
    }
    let (order_by, joins) = lower_order_items(model, order_by)?;
    if !joins.is_empty() {
        return Err(QueryError::BoundedDmlUnsupported {
            model: model.name,
            reason: crate::core::BoundedDmlReason::RelationOrderBy,
        });
    }
    bound_dml_columns(model, where_clause, order_by, limit, offset)
}

/// [`bound_dml_where`] with its order already lowered to `model`'s columns.
pub(crate) fn bound_dml_columns(
    model: &'static ModelSchema,
    where_clause: WhereExpr,
    mut order_by: Vec<OrderItem>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<WhereExpr, QueryError> {
    use crate::core::BoundedDmlReason as Why;
    if limit.is_none() && offset.is_none() {
        return Ok(where_clause);
    }
    let refuse = |reason| {
        Err(QueryError::BoundedDmlUnsupported {
            model: model.name,
            reason,
        })
    };
    if check_slice(model, limit, offset).is_err() {
        return refuse(Why::Negative);
    }
    let mut pks = model.fields.iter().filter(|f| f.primary_key);
    let pk = match (pks.next(), pks.next()) {
        (Some(pk), None) => pk,
        _ => return refuse(Why::NoSinglePrimaryKey),
    };
    // PK tiebreaker: ties must not pick a different row set each run.
    let has_pk = order_by
        .iter()
        .any(|o| matches!(o, OrderItem::Column { column, .. } if *column == pk.column));
    if !has_pk {
        order_by.push(OrderItem::column(pk.column, false));
    }
    let mut inner = SelectQuery::new(model);
    inner.where_clause = where_clause.clone();
    inner.order_by = order_by;
    inner.limit = limit;
    inner.offset = offset;
    inner.projection = Some(vec![pk.column]);
    let bound = WhereExpr::InSubquery {
        column: pk.column,
        negated: false,
        subquery: Box::new(inner),
    };
    Ok(if where_clause.is_empty() {
        bound
    } else {
        WhereExpr::And(vec![where_clause, bound])
    })
}

/// Parse a `key`/`value` pair through the lookup grammar into one
/// [`PendingFilter`]. Shared by [`QuerySet::filter`] and
/// [`QuerySet::exclude`], so the `__lookup` grammar cannot drift
/// between them.
fn parse_to_pending(key: &str, value: SqlValue) -> PendingFilter {
    match parse_lookup(key, value) {
        Ok(ParsedLookup::Raw { field, op, value }) => {
            PendingFilter::Raw(RawFilter { field, op, value })
        }
        Ok(ParsedLookup::DateTransform {
            field,
            transform,
            op,
            value,
        }) => PendingFilter::DateTransform(DateTransformFilter {
            field,
            transform,
            op,
            value,
        }),
        Ok(ParsedLookup::RelationSpan { raw_key, value }) => {
            PendingFilter::RelationSpan { raw_key, value }
        }
        Err(e) => PendingFilter::Error(e),
    }
}

fn resolve_pending(
    model: &'static ModelSchema,
    pending: Vec<PendingFilter>,
) -> Result<WhereExpr, QueryError> {
    let mut nodes: Vec<WhereExpr> = Vec::with_capacity(pending.len());
    for entry in pending {
        nodes.push(resolve_one_pending(model, entry)?);
    }
    Ok(WhereExpr::And(nodes))
}

/// Lower a single [`PendingFilter`] to a [`WhereExpr`]. Split out of
/// [`resolve_pending`]'s loop so [`PendingFilter::Negated`] can
/// resolve its inner entry recursively.
fn resolve_one_pending(
    model: &'static ModelSchema,
    entry: PendingFilter,
) -> Result<WhereExpr, QueryError> {
    Ok(match entry {
        PendingFilter::Raw(raw) => WhereExpr::Predicate(resolve_filter(model, raw)?),
        PendingFilter::DateTransform(dt) => resolve_date_transform(model, dt)?,
        // `where_raw` and `Q` take column names as given, so check them here.
        PendingFilter::Resolved(filter) => {
            let expr = WhereExpr::Predicate(filter);
            expr.validate(model)?;
            expr
        }
        PendingFilter::Expr(expr) => {
            expr.validate(model)?;
            expr
        }
        PendingFilter::Negated(inner) => {
            WhereExpr::Not(Box::new(resolve_one_pending(model, *inner)?))
        }
        // A JSON key path needs no JOIN, so it works here too.
        PendingFilter::RelationSpan { raw_key, value } if json_key_field(model, &raw_key) => {
            json_key_filter(model, &raw_key, value)?
        }
        // `lower_relation_spans` turns spans into `Expr` plus JOINs on
        // the SELECT path. One arriving here means update / delete /
        // aggregate, which cannot carry a JOIN. Resolve it first to
        // tell a real span (resolves, so report "unsupported here")
        // from a bad suffix like `status__bogus` (whose first segment
        // is not an FK, so keep the original `UnknownLookup`).
        PendingFilter::RelationSpan { raw_key, value } => {
            return match resolve_span(model, &raw_key, value) {
                Ok(_) => Err(QueryError::RelationSpanUnsupportedHere { key: raw_key }),
                Err(e) => Err(e),
            }
        }
        // Surface the deferred lookup-parse error at `compile()`.
        PendingFilter::Error(e) => return Err(e),
    })
}

fn resolve_filter(model: &'static ModelSchema, raw: RawFilter) -> Result<Filter, QueryError> {
    let field = model
        .field(&raw.field)
        .ok_or_else(|| QueryError::UnknownField {
            model: model.name,
            field: raw.field.clone(),
        })?;
    query::check_value_type(model, field, raw.op, &raw.value)?;

    Ok(Filter {
        column: field.column,
        op: raw.op,
        value: raw.value,
    })
}

/// Whether `raw_key` starts with a JSON field of `model`, so its other
/// segments are key-path steps rather than a relation span.
fn json_key_field(model: &'static ModelSchema, raw_key: &str) -> bool {
    raw_key
        .split_once("__")
        .is_some_and(|(first, _)| model.field(first).is_some_and(|f| f.ty == FieldType::Json))
}

/// `data__a__b[__op]` on a JSON field. The middle segments are keys, the
/// last is an op when it is a lookup suffix; the value's type picks the
/// [`crate::core::JsonAs`]. A key that looks like a suffix needs `funcs::json_path`.
fn json_key_filter(
    model: &'static ModelSchema,
    raw_key: &str,
    value: SqlValue,
) -> Result<WhereExpr, QueryError> {
    let (name, rest) = raw_key.split_once("__").unwrap_or((raw_key, ""));
    let field = model.field(name).ok_or_else(|| QueryError::UnknownField {
        model: model.name,
        field: name.to_owned(),
    })?;
    json_key_where(Expr::Column(field.column), name, rest, value)
}

/// The predicate for `<field>__<rest>` on the JSON `source`, shared with the
/// ViewSet and ListView `filter_json_paths`.
pub(crate) fn json_key_where(
    source: Expr,
    field: &str,
    rest: &str,
    value: SqlValue,
) -> Result<WhereExpr, QueryError> {
    use crate::core::{JsonAs, JsonPathStep};
    let segs: Vec<&str> = rest.split("__").collect();
    let unknown = || QueryError::UnknownLookup {
        field: field.to_owned(),
        suffix: rest.to_owned(),
    };
    let (keys, suffix) = match segs.split_last() {
        Some((last, keys)) if !keys.is_empty() && is_lookup_suffix(last) => (keys, *last),
        _ => (&segs[..], "exact"),
    };
    if keys.iter().any(|k| k.is_empty() || is_lookup_suffix(k)) {
        return Err(unknown());
    }
    let (op, value) = match parse_lookup(&format!("{field}__{suffix}"), value)? {
        ParsedLookup::Raw { op, value, .. } => (op, value),
        _ => return Err(unknown()),
    };
    let scalar = JsonAs::of_value;
    let as_ = match (op, &value) {
        (Op::IsNull, _) | (Op::Eq | Op::Ne, SqlValue::Null) => Some(JsonAs::Bool),
        (Op::Eq | Op::Ne | Op::JsonContains, SqlValue::Json(_)) => Some(JsonAs::Json),
        (Op::In | Op::NotIn, SqlValue::List(items)) => match items.split_first() {
            // The writer ignores the type of an empty list.
            None => Some(JsonAs::String),
            Some((first, others)) => {
                scalar(first).filter(|t| others.iter().all(|v| scalar(v) == Some(*t)))
            }
        },
        (
            Op::Eq
            | Op::Ne
            | Op::Gt
            | Op::Gte
            | Op::Lt
            | Op::Lte
            | Op::LikeEscaped
            | Op::ILikeEscaped,
            v,
        ) => scalar(v),
        _ => return Err(unknown()),
    };
    // A bool takes only `exact`, `ne`, `in` and `isnull`.
    let as_ = as_.filter(|t| {
        *t != JsonAs::Bool || matches!(op, Op::Eq | Op::Ne | Op::IsNull | Op::In | Op::NotIn)
    });
    let Some(as_) = as_ else {
        return Err(QueryError::InvalidLookupValue {
            field: field.to_owned(),
            suffix: rest.to_owned(),
            expected: "a number, string or bool (a list of one of them for `in`), or JSON for `exact` / `contains`",
            actual: sql_value_shape_name(&value),
        });
    };
    let path = |as_| Expr::JsonPath {
        source: Box::new(source.clone()),
        path: keys
            .iter()
            .map(|k| JsonPathStep::Key((*k).to_owned()))
            .collect(),
        as_,
    };
    let compare = WhereExpr::ExprCompare {
        lhs: path(as_),
        op,
        rhs: Expr::Literal(value),
    };
    if as_ != JsonAs::Json {
        return Ok(compare);
    }
    // A missing key reads as NULL; guard it so `exclude` is the exact complement.
    Ok(WhereExpr::And(vec![
        WhereExpr::ExprCompare {
            lhs: path(JsonAs::Json),
            op: Op::Ne,
            rhs: Expr::Literal(SqlValue::Null),
        },
        compare,
    ]))
}

/// Resolve a relation-spanning lookup key into its FK-chain LEFT JOINs
/// plus an aliased `ExprCompare` predicate.
///
/// A key such as `author__profile__bio__icontains` splits into three
/// parts. Leading segments naming an FK or O2O field are JOIN hops.
/// The first non-FK segment, or the last one, is the terminal column.
/// Anything after that is a lookup suffix, re-parsed through
/// [`parse_lookup`] and applied to the aliased column.
///
/// If the first segment is not an FK, the key is not a span at all,
/// for example `pages__bogus`. The original
/// [`QueryError::UnknownLookup`] is returned so the error stays the
/// same as before.
fn resolve_span(
    model: &'static ModelSchema,
    raw_key: &str,
    value: SqlValue,
) -> Result<(Vec<Join>, WhereExpr), QueryError> {
    let segs: Vec<&str> = raw_key.split("__").collect();
    // The FK-chain walk is shared with the `order_by` path.
    let (joins, prev_alias, current, term_i) = resolve_span_chain(model, raw_key)?;

    let term_field = current
        .field(segs[term_i])
        .ok_or_else(|| QueryError::UnknownField {
            model: current.name,
            field: segs[term_i].to_owned(),
        })?;
    let suffix_segs = &segs[term_i + 1..];

    // Re-parse any trailing suffix through the normal grammar; bare
    // span (no suffix) is an exact match.
    let (op, value, transform) = if suffix_segs.is_empty() {
        (Op::Eq, value, None)
    } else {
        let synth = format!("{}__{}", term_field.name, suffix_segs.join("__"));
        match parse_lookup(&synth, value) {
            Ok(ParsedLookup::Raw { op, value, .. }) => (op, value, None),
            Ok(ParsedLookup::DateTransform {
                transform,
                op,
                value,
                ..
            }) => (op, value, Some(transform)),
            // A trailing suffix still unknown here is a real typo on
            // the terminal field.
            Ok(ParsedLookup::RelationSpan { .. }) => {
                return Err(QueryError::UnknownLookup {
                    field: term_field.name.to_owned(),
                    suffix: suffix_segs.join("__"),
                })
            }
            Err(e) => return Err(e),
        }
    };
    let value = match transform {
        None => {
            let value = value.fit_integer(term_field.ty);
            query::check_value_type(current, term_field, op, &value)?;
            value
        }
        Some(part) => {
            check_date_part(current, term_field, part, &value)?;
            value
        }
    };
    let column = Expr::AliasedColumn {
        alias: prev_alias,
        column: term_field.column,
    };
    let lhs = match transform {
        None => column,
        Some(kind) => Expr::Function {
            kind,
            args: vec![column],
        },
    };
    let predicate = WhereExpr::ExprCompare {
        lhs,
        op,
        rhs: Expr::Literal(value),
    };
    Ok((joins, predicate))
}

fn duplicate_join_alias(alias: &str) -> QueryError {
    QueryError::DuplicateJoinAlias {
        alias: alias.to_owned(),
    }
}

/// Add a span or `order_by` join unless its path is already joined. An
/// ad-hoc join under the alias is reused only if it joins the same table
/// on the same columns; otherwise the lookup would read the wrong table.
fn merge_relation_join(
    joins: &mut Vec<Join>,
    ad_hoc: &[&'static str],
    j: Join,
) -> Result<(), QueryError> {
    match joins.iter().find(|e| e.alias == j.alias) {
        Some(e) if ad_hoc.contains(&j.alias) && !same_join(e, &j) => {
            Err(duplicate_join_alias(j.alias))
        }
        Some(_) => Ok(()),
        None => {
            joins.push(j);
            Ok(())
        }
    }
}

/// Same target table and the same `a = b` column pair, in either order.
fn same_join(a: &Join, b: &Join) -> bool {
    let pair = |j: &Join| match &j.on {
        WhereExpr::ExprCompare {
            lhs,
            op: Op::Eq,
            rhs,
        } => Some((lhs.clone(), rhs.clone())),
        _ => None,
    };
    a.target.table == b.target.table
        && match (pair(a), pair(b)) {
            (Some((l, r)), Some(other)) => other == (l.clone(), r.clone()) || other == (r, l),
            _ => false,
        }
}

/// Deepest relation path a span or `select_related` may walk. It bounds the
/// interned aliases by the schema's FK paths, so user-built lookups
/// (`parent__parent__…`) cannot grow the set without limit.
const MAX_RELATION_HOPS: usize = 6;

/// The alias the relation `path` of `model` joins under; `field` is its last
/// hop. The one place it is chosen, so every join over one path dedupes.
pub(crate) fn relation_alias(
    model: &ModelSchema,
    field: &FieldSchema,
    path: &str,
) -> Result<&'static str, QueryError> {
    if let Some(renamed) = joins::renamed_alias(model.table, path) {
        return intern_join_alias(&renamed);
    }
    if path == field.name {
        return Ok(field.name);
    }
    intern_join_alias(path)
}

/// A `&'static` join alias for a multi-hop path (`author__profile`),
/// leaked once per distinct path rather than once per `compile()`.
fn intern_join_alias(path: &str) -> Result<&'static str, QueryError> {
    use std::sync::{OnceLock, PoisonError, RwLock};
    static ALIASES: OnceLock<RwLock<HashSet<&'static str>>> = OnceLock::new();
    if path.split("__").count() > MAX_RELATION_HOPS {
        return Err(QueryError::RelationPathTooDeep {
            path: path.to_owned(),
            max: MAX_RELATION_HOPS,
        });
    }
    let set = ALIASES.get_or_init(RwLock::default);
    // Read first: after warm-up every lookup is a hit and runs in parallel.
    if let Some(alias) = set.read().unwrap_or_else(PoisonError::into_inner).get(path) {
        return Ok(alias);
    }
    let mut set = set.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(alias) = set.get(path) {
        return Ok(alias);
    }
    let alias: &'static str = Box::leak(path.into());
    set.insert(alias);
    Ok(alias)
}

/// Walk a relation-span path's FK / O2O hops into LEFT JOINs. Shared
/// by [`resolve_span`] (the `filter()` path) and [`lower_order_items`]
/// (the `order_by()` path), so the two cannot drift.
///
/// Returns the JOINs, the alias of the table holding the terminal
/// column, that table's schema, and the index of the terminal segment
/// in the `__`-split key. The terminal column is
/// `current.field(segs[term_i])`; callers turn it into a predicate or
/// an `OrderItem`.
///
/// Returns the original [`QueryError::UnknownLookup`] when the first
/// segment is not an FK, so non-span keys keep their existing error.
fn resolve_span_chain(
    model: &'static ModelSchema,
    raw_key: &str,
) -> Result<(Vec<Join>, &'static str, &'static ModelSchema, usize), QueryError> {
    let segs: Vec<&str> = raw_key.split("__").collect();
    let mut joins: Vec<Join> = Vec::new();
    let mut current: &'static ModelSchema = model;
    let mut prev_alias: &'static str = model.table;
    let mut alias_path = String::new();
    let mut term_i = segs.len() - 1;
    for (i, seg) in segs.iter().enumerate() {
        let is_last = i + 1 == segs.len();
        let field = current.field(seg);
        let fk = field.and_then(|f| match f.relation {
            Some(Relation::Fk { to, on }) | Some(Relation::O2O { to, on }) => Some((f, to, on)),
            _ => None,
        });
        match fk {
            // An FK that isn't the final segment is a JOIN hop.
            Some((field, to, on)) if !is_last => {
                let target = ModelEntry::for_table(to).map(|e| e.schema).ok_or_else(|| {
                    QueryError::UnknownField {
                        model: current.name,
                        field: if crate::core::is_temp_table_name(to) {
                            format!("{seg} ({})", temp_fk_target(to))
                        } else {
                            format!("{seg} (target table `{to}` not registered)")
                        },
                    }
                })?;
                // `parent_id__isnull`: a lookup after the FK column, not a hop.
                let next = segs[i + 1];
                if target.field(next).is_none() && is_lookup_suffix(next) {
                    term_i = i;
                    break;
                }
                // The first hop's alias is the schema's field name; deeper
                // ones are interned. Same scheme as `lower_select_related`,
                // so a span and a `select_related` over one path dedupe.
                if !alias_path.is_empty() {
                    alias_path.push_str("__");
                }
                alias_path.push_str(seg);
                let alias = relation_alias(model, field, &alias_path)?;
                // A span only filters or orders, so it projects nothing:
                // extra columns broke DISTINCT, values() and IN subqueries.
                joins.push(Join {
                    target,
                    alias,
                    kind: JoinKind::Left,
                    on: WhereExpr::ExprCompare {
                        lhs: Expr::AliasedColumn {
                            alias: prev_alias,
                            column: field.column,
                        },
                        op: Op::Eq,
                        rhs: Expr::AliasedColumn { alias, column: on },
                    },
                    project: Vec::new(),
                });
                current = target;
                prev_alias = alias;
            }
            _ => {
                term_i = i;
                break;
            }
        }
    }

    // No hop consumed means the first segment is not an FK, so this is
    // an unknown suffix on a scalar field. Return the original error:
    // `pages__bogus` gives `UnknownLookup { pages, bogus }`.
    if joins.is_empty() {
        let suffix = raw_key.splitn(2, "__").nth(1).unwrap_or("").to_owned();
        return Err(QueryError::UnknownLookup {
            field: segs.first().map_or_else(String::new, |s| (*s).to_owned()),
            suffix,
        });
    }

    Ok((joins, prev_alias, current, term_i))
}

/// Pre-pass over the pending filters. Lowers every
/// [`PendingFilter::RelationSpan`], including ones nested in a
/// [`PendingFilter::Negated`] from `exclude`, into a resolved `Expr`
/// predicate and collects the FK-chain JOINs. Returns the rewritten
/// pending list and the JOINs for the SELECT path to merge by alias.
fn lower_relation_spans(
    model: &'static ModelSchema,
    pending: Vec<PendingFilter>,
) -> Result<(Vec<PendingFilter>, Vec<Join>), QueryError> {
    let mut joins: Vec<Join> = Vec::new();
    let mut out = Vec::with_capacity(pending.len());
    for pf in pending {
        out.push(convert_relation_span(model, pf, &mut joins)?);
    }
    Ok((out, joins))
}

fn convert_relation_span(
    model: &'static ModelSchema,
    pf: PendingFilter,
    joins: &mut Vec<Join>,
) -> Result<PendingFilter, QueryError> {
    Ok(match pf {
        PendingFilter::RelationSpan { raw_key, value } if json_key_field(model, &raw_key) => {
            PendingFilter::Expr(json_key_filter(model, &raw_key, value)?)
        }
        PendingFilter::RelationSpan { raw_key, value } => {
            let (jns, predicate) = resolve_span(model, &raw_key, value)?;
            for j in jns {
                if !joins.iter().any(|e| e.alias == j.alias) {
                    joins.push(j);
                }
            }
            PendingFilter::Expr(predicate)
        }
        PendingFilter::Negated(inner) => {
            PendingFilter::Negated(Box::new(convert_relation_span(model, *inner, joins)?))
        }
        other => other,
    })
}

/// Resolve a [`DateTransformFilter`] into a `WhereExpr::ExprCompare`.
/// The field is looked up in the schema and wrapped in its
/// [`ScalarFn`], such as `EXTRACT(YEAR FROM …)`, on the left. The
/// bound value becomes a literal on the right.
///
/// The value is checked against the extracted part, not the column's own type.
fn resolve_date_transform(
    model: &'static ModelSchema,
    dt: DateTransformFilter,
) -> Result<WhereExpr, QueryError> {
    let field = model
        .field(&dt.field)
        .ok_or_else(|| QueryError::UnknownField {
            model: model.name,
            field: dt.field.clone(),
        })?;
    check_date_part(model, field, dt.transform, &dt.value)?;
    Ok(date_transform_where(
        field.column,
        dt.transform,
        dt.op,
        dt.value,
    ))
}

/// `value` can be compared with `part` of a date: a `Date` with `__date`, a
/// number with the others. Lists and `NULL` carry no type to check.
fn check_date_part(
    model: &'static ModelSchema,
    field: &FieldSchema,
    part: ScalarFn,
    value: &SqlValue,
) -> Result<(), QueryError> {
    let expected = match part {
        ScalarFn::TruncDate => FieldType::Date,
        _ => FieldType::I64,
    };
    let fits = |ty: FieldType| match expected {
        FieldType::Date => ty == FieldType::Date,
        _ => matches!(
            ty,
            FieldType::I16
                | FieldType::I32
                | FieldType::I64
                | FieldType::F32
                | FieldType::F64
                | FieldType::Decimal
        ),
    };
    match value.field_type() {
        Some(actual) if !fits(actual) => Err(QueryError::TypeMismatch {
            model: model.name,
            field: field.name.to_owned(),
            expected,
            actual,
        }),
        _ => Ok(()),
    }
}

/// `<transform>(column) <op> value`, shared with the ViewSet filters.
pub(crate) fn date_transform_where(
    column: &'static str,
    transform: ScalarFn,
    op: Op,
    value: SqlValue,
) -> WhereExpr {
    WhereExpr::ExprCompare {
        lhs: Expr::Function {
            kind: transform,
            args: vec![Expr::Column(column)],
        },
        op,
        rhs: Expr::Literal(value),
    }
}

fn resolve_assignment(
    model: &'static ModelSchema,
    raw: RawAssignment,
) -> Result<Assignment, QueryError> {
    let field = model
        .field(&raw.field)
        .ok_or_else(|| QueryError::UnknownField {
            model: model.name,
            field: raw.field.clone(),
        })?;

    if let Some(value_ty) = raw.value.field_type() {
        if value_ty != field.ty {
            return Err(QueryError::TypeMismatch {
                model: model.name,
                field: raw.field,
                expected: field.ty,
                actual: value_ty,
            });
        }
    }

    Ok(Assignment {
        column: field.column,
        value: raw.value.into(),
    })
}

/// Resolve a [`RawExprAssignment`] (the `F()` SET path) against the
/// schema. The field name and every column reference in the
/// expression tree are checked. The literal type check that
/// [`resolve_assignment`] does for [`SqlValue`] is skipped: the right
/// side may be a column reference or arithmetic, whose type is only
/// known per row.
fn resolve_assignment_expr(
    model: &'static ModelSchema,
    raw: RawExprAssignment,
) -> Result<Assignment, QueryError> {
    let field = model
        .field(&raw.field)
        .ok_or_else(|| QueryError::UnknownField {
            model: model.name,
            field: raw.field.clone(),
        })?;
    query::validate_expr_columns(model, &raw.value)?;
    Ok(Assignment {
        column: field.column,
        value: raw.value,
    })
}

// ------------------------------------------------------------------ AggregateBuilder

/// Fluent builder for [`AggregateQuery`]. Constructed via [`QuerySet::aggregate`].
pub struct AggregateBuilder<T: Model> {
    qs: QuerySet<T>,
    group_by: Vec<&'static str>,
    group_by_exprs: Vec<GroupExpr>,
    aggregates: Vec<(Cow<'static, str>, AggregateExpr)>,
    /// Aliases: annotations you can use in
    /// `.filter(name, …)` and `.order_by([(name, …)])`, but that never
    /// appear in the SELECT list. `compile()` lifts the expression
    /// into the predicate or ORDER item.
    aliases: Vec<(Cow<'static, str>, AggregateExpr)>,
    having: Option<WhereExpr>,
    order_by: Vec<OrderKey<'static>>,
    limit: Option<i64>,
    offset: Option<i64>,
    /// First builder-time validation error, surfaced from `compile()`.
    /// An example is `.filter(alias, Op::JsonContains, …)` on an
    /// annotation alias: the JSON ops need dialect-specific writers
    /// that do not work against an aggregate on the left. Only the
    /// first error is kept, so later calls cannot mask the cause.
    deferred_error: Option<QueryError>,
    /// The GROUP BY `compile()` infers when `.group_by(...)` is not called.
    grouping: Grouping,
}

/// The GROUP BY an [`AggregateBuilder`] infers, set by how it was opened.
enum Grouping {
    /// `.aggregate()`: no GROUP BY, one summary row.
    Whole,
    /// `.annotate(..)` or a relation aggregate: GROUP BY every scalar
    /// column, so each row keeps its own columns (shape 3).
    PerRow,
    /// `.values(cols)`: GROUP BY those columns (shape 2).
    Values(Vec<&'static str>),
}

impl<T: Model> AggregateBuilder<T> {
    /// Add a `GROUP BY` field: a typed column of `T` (`Post::author`),
    /// or a field or column name. Call multiple times to group by more.
    ///
    /// An explicit `.group_by(...)` always wins. Paired with
    /// [`Self::values`], the explicit list reaches the writer while
    /// the values list still drives the SELECT projection.
    #[must_use]
    pub fn group_by(mut self, column: impl crate::core::ColumnOf<'static, T>) -> Self {
        self.group_by.push(column.field_name());
        self
    }

    /// Group by an expression and return its value as `name` in each row. It
    /// adds to `.group_by(...)` and `.values(...)` columns, and
    /// [`Self::order_by`] takes `name` too.
    ///
    /// ```
    /// # #[derive(rustango::Model)]
    /// # #[rustango(table = "doc_gbe_order")]
    /// # pub struct Order {
    /// #     #[rustango(primary_key)] pub id: i64,
    /// #     pub placed_at: chrono::DateTime<chrono::Utc>,
    /// # }
    /// # fn main() {
    /// use rustango::core::aggregates::count_all;
    /// use rustango::core::funcs::bucket;
    /// use rustango::core::{Column as _, DateKind};
    /// let query = Order::objects()
    ///     .aggregate()
    ///     .group_by_expr("month", bucket(Order::placed_at.f(), DateKind::Month))
    ///     .annotate("orders", count_all().into())
    ///     .order_by(&[("month", false)])
    ///     .compile()
    ///     .unwrap();
    /// # let _ = query;
    /// # }
    /// ```
    ///
    /// `compile()` refuses a `name` that is a column or used twice.
    #[must_use]
    pub fn group_by_expr(mut self, name: &'static str, expr: impl IntoModelExpr<T>) -> Self {
        let key = GroupExpr::named(name, expr.into_model_expr());
        self.group_by_exprs.push(key);
        self
    }

    /// Set the projection column list. Same as [`QuerySet::values`],
    /// but usable mid-chain when you started from `.aggregate()`.
    #[must_use]
    pub fn values(mut self, columns: &[&'static str]) -> Self {
        self.grouping = Grouping::Values(columns.to_vec());
        self
    }

    /// Add an aggregate expression under `alias` (e.g. `"post_count"`).
    #[must_use]
    pub fn annotate(mut self, alias: &'static str, expr: AggregateExpr) -> Self {
        self.aggregates.push((Cow::Borrowed(alias), expr));
        self
    }

    /// Project a correlated scalar subquery under `alias`.
    /// Shorthand for [`Self::annotate`]
    /// with [`crate::core::subquery::scalar_subquery`]. `inner` must
    /// return one column and at most one row.
    #[must_use]
    pub fn annotate_subquery(self, alias: &'static str, inner: SelectQuery) -> Self {
        self.annotate(alias, subquery::scalar_subquery(inner))
    }

    /// A relation aggregate is per parent row, so `.aggregate()` keeps
    /// each row's own columns once one is added.
    fn keep_rows(&mut self) {
        if matches!(self.grouping, Grouping::Whole) {
            self.grouping = Grouping::PerRow;
        }
    }

    /// Resolve a relation `name` (reverse-FK, M2M or generic-FK) into
    /// a correlated `RelatedAggregate` and stage it on this builder.
    /// Shared with [`QuerySet::annotate_count`] and friends, so a
    /// query can chain several relation aggregates. Errors go to
    /// `self.deferred_error` and surface from `compile()`.
    fn push_relation_aggregate(
        &mut self,
        name: &str,
        column: Option<&'static str>,
        agg: AggregateExpr,
        suffix: &str,
    ) {
        self.keep_rows();
        // `<name>_count` (no column) or `<name>_<suffix>_<column>`.
        let alias = || match column {
            Some(col) => Cow::Owned(format!("{name}_{suffix}_{col}")),
            None => Cow::Owned(format!("{name}_{suffix}")),
        };
        let rel_kind = |a: &AggregateExpr| match a {
            AggregateExpr::Agg { func, .. } => match func {
                AggFunc::Sum => RelAggKind::Sum,
                AggFunc::Avg => RelAggKind::Avg,
                AggFunc::Max => RelAggKind::Max,
                AggFunc::Min => RelAggKind::Min,
                _ => RelAggKind::Count,
            },
            _ => RelAggKind::Count,
        };

        // `column` belongs to the related model: any of `models` may name it.
        let unknown = |models: &[&'static ModelSchema]| {
            let col = column?;
            let model = models.first()?;
            let known = models.iter().any(|m| m.field_by_column(col).is_some());
            (!known).then(|| QueryError::UnknownField {
                model: model.name,
                field: col.to_owned(),
            })
        };

        // Reverse-FK relation — aggregate over the child table directly.
        if let Some(rel) = T::reverse_relations().iter().find(|r| r.name == name) {
            if let Some(e) = unknown(&[rel.child_schema]) {
                self.deferred_error.get_or_insert(e);
                return;
            }
            let expr = AggregateExpr::RelatedAggregate(Box::new(subquery::reverse_has_aggregate(
                rel, agg,
            )));
            self.aggregates.push((alias(), expr));
            return;
        }

        // Many-to-many: `Count` over the junction table, and the other
        // aggregates over a target column reached through it. Only the model
        // that owns the target table knows all its columns; without one, the
        // column is not checked.
        if let Some(m2m) = T::SCHEMA.m2m.iter().find(|m| m.name == name) {
            let targets: Vec<_> = crate::core::inventory::iter::<ModelEntry>
                .into_iter()
                .map(|e| e.schema)
                .filter(|s| s.table == m2m.to && s.owns_table())
                .collect();
            if let Some(e) = unknown(&targets) {
                self.deferred_error.get_or_insert(e);
                return;
            }
            let pk = T::SCHEMA.primary_key().map_or("id", |f| f.column);
            let expr = AggregateExpr::RelatedAggregate(Box::new(subquery::m2m_has_aggregate(
                m2m,
                pk,
                rel_kind(&agg),
                column,
            )));
            self.aggregates.push((alias(), expr));
            return;
        }

        // Generic-FK — aggregate over the polymorphic child table,
        // discriminated by content type.
        if let Some(g) = T::generic_reverse_relations()
            .iter()
            .find(|g| g.name == name)
        {
            if let Some(e) = unknown(&[g.child_schema]) {
                self.deferred_error.get_or_insert(e);
                return;
            }
            let expr = AggregateExpr::RelatedAggregate(Box::new(subquery::generic_has_aggregate(
                g,
                T::SCHEMA,
                rel_kind(&agg),
                column,
            )));
            self.aggregates.push((alias(), expr));
            return;
        }

        self.deferred_error.get_or_insert(QueryError::UnknownField {
            model: T::SCHEMA.name,
            field: name.to_owned(),
        });
    }

    /// The `<name>_exists` companion of
    /// [`Self::push_relation_aggregate`], projecting
    /// `CASE WHEN EXISTS(...) THEN 1 ELSE 0`. It reuses the `QuerySet`
    /// resolver, so the reverse-FK / M2M / GFK logic lives in one
    /// place.
    fn push_relation_exists(&mut self, name: &str) {
        self.keep_rows();
        match QuerySet::<T>::resolve_rel_exists(name, /*negated=*/ false) {
            Some(exists) => {
                let expr =
                    AggregateExpr::RelatedAggregate(Box::new(subquery::exists_as_int(exists)));
                self.aggregates
                    .push((Cow::Owned(format!("{name}_exists")), expr));
            }
            None => {
                self.deferred_error.get_or_insert(QueryError::UnknownField {
                    model: T::SCHEMA.name,
                    field: name.to_owned(),
                });
            }
        }
    }

    /// Chain a relation `COUNT` onto an existing aggregate builder,
    /// like [`QuerySet::annotate_count`], so two relation counts fit in
    /// one query:
    /// `Post::objects().annotate_count("comments").annotate_count("likes")`.
    #[must_use]
    pub fn annotate_count(mut self, name: &str) -> Self {
        self.push_relation_aggregate(name, None, AggregateExpr::Count(None), "count");
        self
    }

    /// Chain a relation `SUM(<column>)`. See [`QuerySet::annotate_sum`].
    #[must_use]
    pub fn annotate_sum(mut self, name: &str, column: &'static str) -> Self {
        self.push_relation_aggregate(name, Some(column), AggregateExpr::Sum(column), "sum");
        self
    }

    /// Chain a relation `AVG(<column>)`. See [`QuerySet::annotate_avg`].
    #[must_use]
    pub fn annotate_avg(mut self, name: &str, column: &'static str) -> Self {
        self.push_relation_aggregate(name, Some(column), AggregateExpr::Avg(column), "avg");
        self
    }

    /// Chain a relation `MAX(<column>)`. See [`QuerySet::annotate_max`].
    #[must_use]
    pub fn annotate_max(mut self, name: &str, column: &'static str) -> Self {
        self.push_relation_aggregate(name, Some(column), AggregateExpr::Max(column), "max");
        self
    }

    /// Chain a relation `MIN(<column>)`. See [`QuerySet::annotate_min`].
    #[must_use]
    pub fn annotate_min(mut self, name: &str, column: &'static str) -> Self {
        self.push_relation_aggregate(name, Some(column), AggregateExpr::Min(column), "min");
        self
    }

    /// Chain a relation `<name>_exists` projection. See
    /// [`QuerySet::annotate_exists`].
    #[must_use]
    pub fn annotate_exists(mut self, name: &str) -> Self {
        self.push_relation_exists(name);
        self
    }

    /// Annotate without projecting. The
    /// expression is registered under `name` and usable in
    /// [`Self::filter`] and [`Self::order_by`], but the writer
    /// **leaves it out of the SELECT list**.
    ///
    /// Use it to filter or order by a derived aggregate without
    /// decoding that column on every row:
    ///
    /// ```ignore
    /// // Authors with > 5 posts, ordered by post count desc — but no post
    /// // count column in the result row.
    /// Author::objects()
    ///     .aggregate()
    ///     .group_by("id")
    ///     .alias("c", count_all().into())
    ///     .filter("c", Op::Gt, 5_i64)
    ///     .order_by(&[("c", true)])
    ///     .compile()?;
    /// // SELECT "id" FROM "author"
    /// // GROUP BY "id"
    /// // HAVING COUNT(*) > $1
    /// // ORDER BY COUNT(*) DESC
    /// ```
    ///
    /// **Order matters**, as with [`Self::annotate`]: call
    /// `.alias(name, ...)` BEFORE the matching `.filter(name, ...)` or
    /// `.order_by([(name, ...)])`, so the lookup can find it.
    ///
    /// If `name` clashes with an annotate alias, the annotate wins.
    #[must_use]
    pub fn alias(mut self, name: &'static str, expr: AggregateExpr) -> Self {
        self.aliases.push((Cow::Borrowed(name), expr));
        self
    }

    /// Add a `HAVING` predicate. Multiple calls AND-join.
    #[must_use]
    pub fn having<E: Into<TypedExpr<T>>>(mut self, predicate: E) -> Self {
        let expr = predicate.into().into_expr();
        match self.having {
            None => self.having = Some(expr),
            Some(ref mut existing) => existing.push_and(expr),
        }
        self
    }

    /// String-keyed filter that routes itself to WHERE or HAVING.
    /// If `field`
    /// matches an annotation alias from [`Self::annotate`], the
    /// predicate joins `HAVING`. Otherwise it goes to the WHERE path
    /// on the underlying `QuerySet`.
    ///
    /// ```ignore
    /// // Authors with > 10 published posts:
    /// Author::objects()
    ///     .aggregate()
    ///     .group_by("id")
    ///     .annotate("post_count", count_all().filter(Post::status.eq("published")).into())
    ///     .filter("post_count", Op::Gt, 10_i64)   // → HAVING (annotation alias)
    ///     .filter("active", Op::Eq, true)         // → WHERE  (model column)
    ///     .compile()?;
    /// ```
    ///
    /// **Order matters**: `.annotate(alias, ...)` must come BEFORE the
    /// matching `.filter(alias, ...)`, because the alias is resolved
    /// at call time, not when the query compiles.
    ///
    /// A misspelled column fails `compile()` on both routes.
    #[must_use]
    pub fn filter(mut self, field: &'static str, op: Op, value: impl Into<SqlValue>) -> Self {
        // Once an error is recorded, ignore later builder calls so the
        // original cause is not masked.
        if self.deferred_error.is_some() {
            return self;
        }
        // Find the AggregateExpr behind the alias. PG forbids
        // SELECT-list aliases in HAVING, so lift the whole expression
        // into the predicate instead of naming the alias:
        // `HAVING COUNT(*) > $1` works on every backend.
        // `.alias()` entries are lift-able too; annotate wins a clash
        // because it comes first.
        let agg = self
            .aggregates
            .iter()
            .chain(self.aliases.iter())
            .find(|(alias, _)| *alias == field)
            .map(|(_, expr)| expr.clone());
        if let Some(agg) = agg {
            // `write_expr_compare` handles the comparison operators
            // plus IN, BETWEEN, IS NULL, LIKE and ILIKE against an
            // aggregate on the left. JSON ops and null-safe equality
            // still need dialect-specific writers that take a `&str`
            // left side, so they are rejected here.
            if matches!(
                op,
                Op::JsonContains
                    | Op::JsonContainedBy
                    | Op::JsonHasKey
                    | Op::JsonHasAnyKey
                    | Op::JsonHasAllKeys
                    | Op::IsDistinctFrom
                    | Op::IsNotDistinctFrom
            ) {
                self.deferred_error = Some(QueryError::HavingOpNotSupported {
                    alias: field.to_owned(),
                    op,
                });
                return self;
            }
            let pred = WhereExpr::ExprCompare {
                lhs: Expr::Aggregate(Box::new(agg)),
                op,
                rhs: Expr::Literal(value.into()),
            };
            match self.having {
                None => self.having = Some(pred),
                Some(ref mut existing) => existing.push_and(pred),
            }
        } else {
            // Forward to the QuerySet's WHERE path, where
            // `resolve_pending` catches a typo'd column at compile().
            self.qs = self.qs.filter_op(field, op, value);
        }
        self
    }

    /// Add `ORDER BY` keys: typed columns of `T` (`Post::views.desc()`),
    /// or by name an annotation alias, a field or column, or a joined
    /// `alias.col`. An unknown name fails `compile()`. `desc = true` → DESC.
    #[must_use]
    pub fn order_by(mut self, items: impl IntoOrderBy<'static, T>) -> Self {
        self.order_by.extend(items.into_order_keys());
        self
    }

    /// Set `LIMIT`.
    #[must_use]
    pub fn limit(mut self, n: i64) -> Self {
        self.limit = Some(n);
        self
    }

    /// Set `OFFSET`.
    #[must_use]
    pub fn offset(mut self, n: i64) -> Self {
        self.offset = Some(n);
        self
    }

    /// Compile to an [`AggregateQuery`] IR.
    ///
    /// # Errors
    /// Returns [`QueryError`] if any filter, aggregate or having clause
    /// names an unknown field, if a limit or offset is negative, if the
    /// queryset was ordered by a column the result does not hold, or if
    /// `.values()` was called without a subsequent aggregating
    /// `.annotate(...)`.
    ///
    /// # GROUP BY inference
    ///
    /// Without an explicit `.group_by(...)`, the builder fills it in:
    ///
    /// * `.values(cols).annotate(agg)` → `GROUP BY cols` (shape 2).
    /// * `.annotate(agg)` (no values) → `GROUP BY` every non-aggregate
    ///   scalar column on the model (shape 3).
    /// * `.annotate(window)` only → no GROUP BY (window functions are
    ///   per-row).
    ///
    /// Explicit `.group_by(...)` always wins.
    pub fn compile(mut self) -> Result<AggregateQuery, QueryError> {
        // Report any deferred builder error first, so the user sees
        // the real cause and not a later compile failure.
        if let Some(e) = self.deferred_error {
            return Err(e);
        }
        let model = T::SCHEMA;
        check_slice(model, self.limit, self.offset)?;
        let is_none = self.qs.is_none;
        let rows_order = RowsOrder::of(&mut self.qs);
        // DISTINCT, a set operation, a derived join or a limit shape the
        // rows, so group the compiled queryset (joins included) as a derived table.
        let (where_clause, mut source, joins) = if self.qs.distinct.is_some()
            // A bad branch too: compiling reports it.
            || !self.qs.compound.as_ref().is_ok_and(Vec::is_empty)
            || !self.qs.subquery_joins.is_empty()
            || self.qs.limit.is_some()
            || self.qs.offset.is_some()
        {
            let select = self.qs.compile()?;
            (WhereExpr::And(Vec::new()), Some(select), Vec::new())
        } else {
            // Fold global scopes into the WHERE so aggregates honour them
            // too: `.count()` on a `published_only` model counts published
            // rows, not the whole table.
            self.qs.apply_global_scopes();
            // Carry the ad-hoc JOINs over so the aggregate can group by a
            // related column, as in `group_by("author.name")`.
            let joins = mem::take(&mut self.qs.ad_hoc_joins);
            (resolve_pending(model, self.qs.pending)?, None, joins)
        };
        // Check every aggregate's columns, so a typo fails here on every
        // backend and never reaches the database.
        let columns = AggregateColumns {
            model,
            joins: &joins,
            source: source.as_ref(),
            annotated: &[],
        };
        for (_alias, expr) in self.aggregates.iter_mut().chain(self.aliases.iter_mut()) {
            columns.resolve(expr)?;
        }
        let mut names: Vec<&str> = self.aggregates.iter().map(|(n, _)| n.as_ref()).collect();
        for key in &mut self.group_by_exprs {
            columns.resolve_in_expr(&mut key.expr)?;
            let Some(name) = key.alias.as_deref() else {
                continue;
            };
            // A column of that name would win over the key on some backends.
            if names.contains(&name) || columns.is_column(name) {
                return Err(QueryError::GroupNameTaken {
                    model: model.name,
                    name: name.to_owned(),
                });
            }
            names.push(name);
        }
        if let Some(having) = &mut self.having {
            let columns = AggregateColumns {
                annotated: &self.aggregates,
                ..columns
            };
            columns.resolve_in_where(having)?;
        }
        // `.order_by((name, desc))` uses the same alias registry as
        // `.filter(name, ...)`. On a match, lift the whole aggregate
        // expression into the `ORDER BY`. That is required for an
        // `.alias()` name, which is not in the SELECT, and harmless
        // for an `.annotate()` one.
        let alias_for = |name: &str| -> Option<AggregateExpr> {
            self.aggregates
                .iter()
                .chain(self.aliases.iter())
                .find(|(a, _)| a.as_ref() == name)
                .map(|(_, e)| e.clone())
        };
        // Dotted order columns, which a derived table must also project.
        let order_join_cols: Vec<&'static str> = self
            .order_by
            .iter()
            .filter_map(|k| match k {
                OrderKey::Name { name, .. } if name.contains('.') => Some(*name),
                _ => None,
            })
            .collect();
        let order_by = self
            .order_by
            .into_iter()
            .map(|key| {
                let (col, desc) = match key {
                    OrderKey::Name { name, desc } => (name, desc),
                    // A typed column is never an alias or a joined name.
                    OrderKey::Typed { field, desc, nulls } => {
                        return Ok(OrderItem::column_with_nulls(
                            model.resolve_column(field)?,
                            desc,
                            nulls,
                        ));
                    }
                };
                let key = self
                    .group_by_exprs
                    .iter()
                    .find(|k| k.alias.as_deref() == Some(col));
                if let Some(key) = key {
                    return Ok(OrderItem::expr(key.expr.clone(), desc));
                }
                Ok(match (alias_for(col), col.split_once('.')) {
                    (Some(agg), _) => OrderItem::expr(Expr::Aggregate(Box::new(agg)), desc),
                    // A dotted `alias.col` names a joined column.
                    (None, Some((alias, column))) => {
                        OrderItem::expr(Expr::AliasedColumn { alias, column }, desc)
                    }
                    // Unchecked, SQLite reads an unknown quoted name as a string.
                    (None, None) => OrderItem::column(model.resolve_column(col)?, desc),
                })
            })
            .collect::<Result<Vec<_>, QueryError>>()?;

        // GROUP BY inference. `.alias()` entries count here too: an
        // `.alias("c", Count(...))` still needs a GROUP BY even
        // though nothing is projected.
        let has_aggregating = self
            .aggregates
            .iter()
            .chain(self.aliases.iter())
            .any(|(_, e)| e.is_aggregating());
        let group_by = if !self.group_by.is_empty() {
            // An explicit `.group_by(...)` always wins. Check the
            // columns now, or a typo would only surface at the DB.
            // A field name resolves to its column. A dotted `alias.col`
            // names a joined table, so the JOIN validates it, not the base model.
            for col in &mut self.group_by {
                if !col.contains('.') {
                    *col = model.resolve_column(col)?;
                }
            }
            self.group_by
        } else if let Grouping::Values(cols) = &self.grouping {
            // `.values(cols)` set. Without an aggregating annotation
            // we'd produce a degenerate `SELECT cols GROUP BY cols`
            // (distinct-projection) — refuse and point the user at
            // the right path for pure projection.
            if !has_aggregating && self.group_by_exprs.is_empty() {
                return Err(QueryError::ValuesRequiresAggregate { cols: cols.clone() });
            }
            for col in cols {
                if !col.contains('.') && model.field_by_column(col).is_none() {
                    return Err(QueryError::UnknownField {
                        model: model.name,
                        field: (*col).to_owned(),
                    });
                }
            }
            cols.clone()
        } else if has_aggregating
            // An expression to group by is as explicit as a column.
            && self.group_by_exprs.is_empty()
            // With only `.alias()` entries a summary row has no columns.
            && (matches!(self.grouping, Grouping::PerRow) || self.aggregates.is_empty())
        {
            // Shape 3: an implicit GROUP BY over every non-aggregate
            // scalar column.
            model.scalar_fields().map(|f| f.column).collect()
        } else {
            // `.aggregate()` sums up the whole set; a pure window
            // annotation or an empty builder needs no GROUP BY either.
            Vec::new()
        };

        let order_by = if order_by.is_empty() {
            rows_order.carry(&ResultRow {
                model,
                group_by: &group_by,
                group_by_exprs: &self.group_by_exprs,
                aggregates: &self.aggregates,
                aliases: &self.aliases,
            })?
        } else {
            order_by
        };

        // `.none().count()` must return zero without scanning a row.
        // Use the same never-match guard as UPDATE / DELETE, and add
        // `LIMIT 0` so the executor stops early even when a GROUP BY
        // could otherwise produce rows.
        let (where_clause, limit) = if is_none {
            (never_match_clause(model, where_clause)?, Some(0))
        } else {
            (where_clause, self.limit)
        };
        if let Some(select) = source.as_mut() {
            let mut read = Vec::new();
            for key in &self.group_by_exprs {
                key.expr.joined_columns(&mut read);
            }
            for (_, agg) in self.aggregates.iter().chain(&self.aliases) {
                agg.joined_columns(&mut read);
            }
            let dotted = group_by.iter().chain(&order_join_cols);
            let dotted = dotted.filter_map(|c| c.split_once('.'));
            for (alias, column) in dotted.chain(read) {
                project_joined_col(model, select, alias, column)?;
            }
        }

        Ok(AggregateQuery {
            model,
            joins,
            where_clause,
            group_by,
            group_by_exprs: self.group_by_exprs,
            aggregates: self.aggregates,
            aliases: self.aliases,
            having: self.having,
            order_by,
            limit,
            offset: self.offset,
            source: source.map(SelectQuery::into_derived),
        })
    }
}

/// The `ORDER BY` a queryset had before it became an aggregate.
struct RowsOrder {
    items: Vec<PendingOrderItem>,
    /// A limit, offset or `distinct_on` took rows by it, so it did its work.
    spent: bool,
}

impl RowsOrder {
    fn of<T: Model>(qs: &mut QuerySet<T>) -> Self {
        qs.apply_reverse();
        let picks = matches!(qs.distinct, Some(DistinctMode::On(_)));
        Self {
            items: qs.order_by.clone(),
            spent: picks || qs.limit.is_some() || qs.offset.is_some(),
        }
    }

    /// This order over the result rows, which must have what it sorts by.
    fn carry(self, row: &ResultRow<'_>) -> Result<Vec<OrderItem>, QueryError> {
        let mut out = Vec::with_capacity(self.items.len());
        for item in self.items {
            match row.order(item) {
                Ok(item) => out.push(item),
                Err(QueryError::OrderNotInResult { .. }) if self.spent => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }
}

/// The order `rows` had, over the result of `query`, which groups them.
#[cfg(feature = "_dynmodels")]
pub(crate) fn carried_order<T: Model>(
    mut rows: QuerySet<T>,
    query: &AggregateQuery,
) -> Result<Vec<OrderItem>, QueryError> {
    RowsOrder::of(&mut rows).carry(&ResultRow {
        model: query.model,
        group_by: &query.group_by,
        group_by_exprs: &query.group_by_exprs,
        aggregates: &query.aggregates,
        aliases: &query.aliases,
    })
}

/// What each result row of an aggregate holds.
struct ResultRow<'a> {
    model: &'static ModelSchema,
    group_by: &'a [&'static str],
    group_by_exprs: &'a [GroupExpr],
    aggregates: &'a [(Cow<'static, str>, AggregateExpr)],
    aliases: &'a [(Cow<'static, str>, AggregateExpr)],
}

impl ResultRow<'_> {
    fn order(&self, item: PendingOrderItem) -> Result<OrderItem, QueryError> {
        let grouped = |name: &str| {
            let field = self.model.field(name);
            field.is_some_and(|f| self.group_by.contains(&f.column))
        };
        if let PendingOrderItem::Field { name, desc, nulls } = &item {
            // The name was a column when it was given: that one first.
            let named = !grouped(name);
            let key = self.group_by_exprs.iter();
            let key = key.filter(|k| k.alias.as_deref() == Some(name));
            let mut key = key.map(|k| k.expr.clone());
            let mut totals = self.aggregates.iter().chain(self.aliases);
            let total = totals.find(|(alias, _)| alias == name);
            let total = total.map(|(_, e)| Expr::Aggregate(Box::new(e.clone())));
            if let Some(expr) = key.next().or(total).filter(|_| named) {
                return Ok(OrderItem::expr_with_nulls(expr, *desc, *nulls));
            }
        }
        let (mut lowered, _) = lower_order_items(self.model, vec![item])?;
        let item = lowered.remove(0);
        let missing = match &item {
            OrderItem::Column { column, .. } => self.missing(&Expr::Column(column)),
            OrderItem::Expr { expr, .. } => self.missing(expr),
            OrderItem::Random => None,
        };
        match missing {
            Some(column) => Err(QueryError::OrderNotInResult {
                model: self.model.name,
                column,
            }),
            None => Ok(item),
        }
    }

    /// The first thing `expr` reads that a result row does not hold.
    fn missing(&self, expr: &Expr) -> Option<String> {
        // With no total and no key, each row is still a row of the model.
        let totals = self.aggregates.iter().chain(self.aliases);
        let rows = self.group_by.is_empty()
            && self.group_by_exprs.is_empty()
            && !totals.clone().any(|(_, e)| e.is_aggregating());
        let own = |c: &str| rows || self.group_by.contains(&c);
        if self.group_by_exprs.iter().any(|k| k.expr == *expr) {
            return None;
        }
        match expr {
            Expr::Column(c) => (!own(c)).then(|| (*c).to_owned()),
            Expr::AliasedColumn { alias, column } => {
                let dotted = format!("{alias}.{column}");
                let held = (*alias == self.model.table && own(column))
                    || self.group_by.contains(&dotted.as_str());
                (!held).then_some(dotted)
            }
            Expr::Literal(_) => None,
            Expr::BinOp { .. }
            | Expr::Function { .. }
            | Expr::Cast { .. }
            | Expr::JsonPath { .. } => expr.value_parts().into_iter().find_map(|p| self.missing(p)),
            // Conditions and queries of their own, which may read any column.
            _ => {
                let mut columns = self.model.scalar_fields();
                let missing = columns.find(|f| !own(f.column));
                missing.map(|f| f.column.to_owned())
            }
        }
    }
}

/// Project the joined `alias.column` out of the derived `select`, where the
/// outer aggregate reads it back as `alias__column`.
fn project_joined_col(
    model: &'static ModelSchema,
    select: &mut SelectQuery,
    alias: &'static str,
    column: &'static str,
) -> Result<(), QueryError> {
    if alias == model.table {
        return Ok(());
    }
    let join = select.joins.iter_mut().find(|j| j.alias == alias);
    // Every UNION branch must project the same columns, so only a
    // plain derived select can grow one.
    match join {
        Some(j) if select.compound.is_empty() => {
            if !j.project.contains(&column) {
                j.project.push(column);
            }
            Ok(())
        }
        _ => Err(QueryError::GroupByJoinUnreachable {
            model: model.name,
            column: format!("{alias}.{column}"),
        }),
    }
}

/// The columns an aggregate may read: the model's own, plus what the
/// joins bring in. The one check behind every aggregate.
struct AggregateColumns<'a> {
    model: &'static ModelSchema,
    joins: &'a [Join],
    /// The derived table, which shows a joined column as `alias__col`.
    source: Option<&'a SelectQuery>,
    /// The projected aggregates, whose aliases HAVING may name on MySQL and
    /// SQLite. Empty while the aggregates themselves are checked.
    annotated: &'a [(Cow<'static, str>, AggregateExpr)],
}

impl AggregateColumns<'_> {
    /// The column `name` stands for: a column first, so a typed key and a
    /// joined column keep their meaning, else a field name.
    fn column(&self, name: &'static str) -> Result<&'static str, QueryError> {
        if self.is_column(name) {
            return Ok(name);
        }
        self.model.resolve_column(name)
    }

    /// Whether `name` is a column the query reads.
    fn is_column(&self, name: &str) -> bool {
        let joined = self
            .joins
            .iter()
            .any(|j| j.target.field_by_column(name).is_some());
        let derived = self.source.is_some_and(|s| {
            s.joins.iter().any(|j| {
                j.project
                    .iter()
                    .any(|c| joins::joined_label(j.alias, c).as_str() == name)
            })
        });
        joined || derived || self.model.field_by_column(name).is_some()
    }

    /// Check `expr`'s columns and rewrite field names to columns.
    fn resolve(&self, expr: &mut AggregateExpr) -> Result<(), QueryError> {
        match expr {
            AggregateExpr::CountAll => Ok(()),
            // An annotation's name means nothing inside another total.
            AggregateExpr::Agg { arg, .. } => AggregateColumns {
                annotated: &[],
                ..*self
            }
            .resolve_in_expr(arg),
            AggregateExpr::ArrayAgg { column: col, .. }
            | AggregateExpr::JsonbAgg { column: col } => {
                *col = self.column(col)?;
                Ok(())
            }
            AggregateExpr::StringAgg {
                column, order_by, ..
            } => {
                *column = self.column(column)?;
                for o in order_by {
                    o.column = self.column(o.column)?;
                }
                Ok(())
            }
            AggregateExpr::Filtered { inner, filter } => {
                filter.validate(self.model)?;
                self.resolve(inner)
            }
            AggregateExpr::Coalesced { inner, .. } => self.resolve(inner),
            // Its own query over the child table.
            AggregateExpr::RelatedAggregate(sub) => match &mut **sub {
                Expr::AggregateSubquery(q) => {
                    let child = AggregateColumns {
                        model: q.model,
                        joins: &q.joins,
                        source: q.source.as_deref(),
                        annotated: &[],
                    };
                    q.aggregates
                        .iter_mut()
                        .try_for_each(|(_, e)| child.resolve(e))
                }
                _ => Ok(()),
            },
            AggregateExpr::Window(w) => self.resolve_window(w),
        }
    }

    /// Field names or columns, rewritten to the columns the writer emits.
    /// A typed key is a column already: only check it is this model's.
    fn resolve_window(&self, w: &mut crate::core::WindowExpr) -> Result<(), QueryError> {
        let model = self.model;
        let resolve = |col: &'static str, typed: bool| match typed {
            true => model.field_by_column(col).map(|f| f.column).ok_or_else(|| {
                QueryError::UnknownField {
                    model: model.name,
                    field: col.to_owned(),
                }
            }),
            false => model.resolve_column(col),
        };
        for (i, col) in w.partition_by.iter_mut().enumerate() {
            *col = resolve(col, w.typed.partition(i))?;
        }
        for (i, o) in w.order_by.iter_mut().enumerate() {
            o.column = resolve(o.column, w.typed.order(i))?;
        }
        for arg in &w.args {
            query::validate_expr_columns(model, arg)?;
        }
        Ok(())
    }

    /// A bare name in HAVING: an annotation alias, as it is, or a column.
    fn having_name(&self, name: &'static str) -> Result<&'static str, QueryError> {
        if self.annotated.iter().any(|(alias, _)| alias == name) {
            return Ok(name);
        }
        self.column(name)
    }

    /// A joined `alias.column` in HAVING. An alias of a derived join, or a
    /// joined model that does not own its table, is left to the database.
    fn check_aliased(&self, alias: &str, column: &str) -> Result<(), QueryError> {
        let joins = self.source.map_or(self.joins, |s| &s.joins);
        let joined = joins.iter().find(|j| j.alias == alias).map(|j| j.target);
        let own = (alias == self.model.table).then_some(self.model);
        match joined.or(own) {
            Some(m) if m.owns_table() && m.field_by_column(column).is_none() => {
                Err(QueryError::UnknownField {
                    model: m.name,
                    field: column.to_owned(),
                })
            }
            _ => Ok(()),
        }
    }

    /// Check each aggregate and column a HAVING predicate holds.
    fn resolve_in_where(&self, having: &mut WhereExpr) -> Result<(), QueryError> {
        match having {
            WhereExpr::And(items) | WhereExpr::Or(items) | WhereExpr::Xor(items) => {
                items.iter_mut().try_for_each(|w| self.resolve_in_where(w))
            }
            WhereExpr::Not(inner) => self.resolve_in_where(inner),
            WhereExpr::ExprCompare { lhs, rhs, .. } => {
                self.resolve_in_expr(lhs)?;
                self.resolve_in_expr(rhs)
            }
            WhereExpr::ColumnCompare(c) => {
                c.column = self.having_name(c.column)?;
                self.resolve_in_expr(&mut c.rhs)
            }
            WhereExpr::Predicate(f) => {
                f.column = self.having_name(f.column)?;
                Ok(())
            }
            WhereExpr::InSubquery { column, .. } => {
                *column = self.having_name(column)?;
                Ok(())
            }
            // Queries of their own.
            WhereExpr::Exists(_) | WhereExpr::NotExists(_) | WhereExpr::RelExists { .. } => Ok(()),
        }
    }

    fn resolve_in_expr(&self, expr: &mut Expr) -> Result<(), QueryError> {
        match expr {
            Expr::Aggregate(agg) => self.resolve(agg),
            Expr::BinOp { left, right, .. } => {
                self.resolve_in_expr(left)?;
                self.resolve_in_expr(right)
            }
            Expr::Function { args, .. } => {
                args.iter_mut().try_for_each(|a| self.resolve_in_expr(a))
            }
            Expr::Cast { expr, .. } => self.resolve_in_expr(expr),
            Expr::JsonPath { source, .. } => self.resolve_in_expr(source),
            Expr::Case { branches, default } => {
                for b in branches {
                    self.resolve_in_where(&mut b.condition)?;
                    self.resolve_in_expr(&mut b.then)?;
                }
                default
                    .as_deref_mut()
                    .map_or(Ok(()), |d| self.resolve_in_expr(d))
            }
            Expr::Column(name) => {
                *name = self.having_name(name)?;
                Ok(())
            }
            Expr::AliasedColumn { alias, column } => self.check_aliased(alias, column),
            // Values, and queries of their own.
            Expr::Literal(_)
            | Expr::OuterRef(_)
            | Expr::Subquery(_)
            | Expr::AggregateSubquery(_)
            | Expr::RelAggregate { .. }
            | Expr::Window(_) => Ok(()),
        }
    }
}

// ====================================================================
// Pure projection — `.values_dict()` / `.values_list()`
// ====================================================================

/// Pure-projection queryset returned by [`QuerySet::values_dict`].
/// Compiles to a `SELECT <cols> FROM …` with the WHERE / ORDER BY /
/// LIMIT / OFFSET / set-algebra branches of the underlying queryset
/// preserved. The terminal is [`Self::fetch`], added by the executor.
pub struct ValuesQuerySet<T: Model> {
    pub(crate) qs: QuerySet<T>,
    pub(crate) cols: Vec<&'static str>,
}

/// Pure-projection queryset returned by [`QuerySet::values_list`].
/// Like [`ValuesQuerySet`], but the fetch yields `Vec<Vec<SqlValue>>`
/// with cells in `cols` order instead of a `HashMap`.
pub struct ValuesListQuerySet<T: Model> {
    pub(crate) qs: QuerySet<T>,
    pub(crate) cols: Vec<&'static str>,
}

/// Single-column projection queryset returned by
/// [`QuerySet::values_list_flat`]. The fetch decodes the column into
/// `Vec<U>` through sqlx's typed scalar path.
pub struct ValuesFlatQuerySet<T: Model> {
    pub(crate) qs: QuerySet<T>,
    pub(crate) col: &'static str,
}

impl<T: Model> ValuesQuerySet<T> {
    /// Compile to a [`SelectQuery`] with `projection` set to the
    /// validated column list.
    ///
    /// # Errors
    /// - [`QueryError::EmptyValuesProjection`] if `cols` is empty.
    /// - [`QueryError::UnknownField`] if any column doesn't exist on
    ///   the model.
    /// - Anything [`QuerySet::compile`] surfaces.
    pub fn compile(self) -> Result<SelectQuery, QueryError> {
        compile_values_select(self.qs, self.cols)
    }

    /// The validated column list, so the fetch in [`crate::sql`] can
    /// pass it to the row decoder.
    #[must_use]
    pub fn columns(&self) -> &[&'static str] {
        &self.cols
    }
}

impl<T: Model> ValuesListQuerySet<T> {
    /// See [`ValuesQuerySet::compile`].
    ///
    /// # Errors
    /// As [`ValuesQuerySet::compile`].
    pub fn compile(self) -> Result<SelectQuery, QueryError> {
        compile_values_select(self.qs, self.cols)
    }

    /// The validated column list, for the terminal fetch.
    #[must_use]
    pub fn columns(&self) -> &[&'static str] {
        &self.cols
    }
}

impl<T: Model> ValuesFlatQuerySet<T> {
    /// Compile to a [`SelectQuery`] with `projection` set to the
    /// single column.
    ///
    /// # Errors
    /// - [`QueryError::UnknownField`] if `col` doesn't exist on the
    ///   model.
    /// - Anything [`QuerySet::compile`] surfaces.
    pub fn compile(self) -> Result<SelectQuery, QueryError> {
        compile_values_select(self.qs, vec![self.col])
    }
}

// ====================================================================
// `.dates(field, kind)` — distinct truncated dates
// ====================================================================

pub use crate::core::DateKind;

/// Builder returned by [`QuerySet::dates`]. Run it with
/// [`crate::sql::fetch_dates_pool`], which emits
/// `SELECT DISTINCT <trunc(col)> AS d FROM (<inner-query>) sub ORDER BY d`.
/// The wrapper keeps the queryset's WHERE, JOINs, LIMIT and ORDER BY,
/// so filters set before `.dates()` still apply.
pub struct DatesQuerySet<T: Model> {
    pub(crate) qs: QuerySet<T>,
    pub(crate) field: &'static str,
    pub(crate) kind: DateKind,
    pub(crate) descending: bool,
}

impl<T: Model> DatesQuerySet<T> {
    /// Reverse the ORDER BY direction. The default is ascending,
    /// oldest first.
    #[must_use]
    pub fn order_desc(mut self, desc: bool) -> Self {
        self.descending = desc;
        self
    }

    /// Check the field and return its column name from the schema.
    ///
    /// # Errors
    /// [`QueryError::UnknownField`] when the model has no such field,
    /// and [`QueryError::TypeMismatch`] when it is not a date or
    /// datetime column.
    pub fn resolve_column(&self) -> Result<&'static str, QueryError> {
        let model: &'static ModelSchema = T::SCHEMA;
        let field = model
            .field(self.field)
            .ok_or_else(|| QueryError::UnknownField {
                model: model.name,
                field: self.field.to_owned(),
            })?;
        // The field must be a Date or DateTime, or the truncation
        // means nothing. Other types would quietly produce garbage on
        // some backends.
        if !matches!(field.ty, FieldType::Date | FieldType::DateTime) {
            return Err(QueryError::TypeMismatch {
                model: model.name,
                field: self.field.to_owned(),
                // Either Date or DateTime is fine; report DateTime as
                // the representative, since truncation always yields
                // a Date whatever the input.
                expected: FieldType::DateTime,
                actual: field.ty,
            });
        }
        Ok(field.column)
    }
}

impl<T: Model> QuerySet<T> {
    /// The distinct date values of `field`, truncated to `kind`.
    ///
    /// Output is ascending by default, oldest first. Chain
    /// [`DatesQuerySet::order_desc`] for newest first.
    ///
    /// Filters, joins and limits on the queryset still apply, so
    /// `.filter(...).dates(...)` only sees matching rows.
    #[must_use]
    pub fn dates(self, field: &'static str, kind: DateKind) -> DatesQuerySet<T> {
        DatesQuerySet {
            qs: self,
            field,
            kind,
            descending: false,
        }
    }

    /// The distinct datetime values of `field`, truncated to `kind`.
    ///
    /// Finer than [`Self::dates`]: as well as `Year`, `Month` and
    /// `Day`, it takes `Hour`, `Minute` and `Second`. Each value is a
    /// `DateTime<Utc>` at the truncated instant.
    #[must_use]
    pub fn datetimes(self, field: &'static str, kind: DateTimeKind) -> DateTimesQuerySet<T> {
        DateTimesQuerySet {
            qs: self,
            field,
            kind,
            descending: false,
        }
    }
}

/// Truncation granularity for [`QuerySet::datetimes`]: year, month,
/// day, hour, minute or second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DateTimeKind {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

/// Builder returned by [`QuerySet::datetimes`]. Like
/// [`DatesQuerySet`], but with finer granularity and a
/// `DateTime<Utc>` return type.
pub struct DateTimesQuerySet<T: Model> {
    pub(crate) qs: QuerySet<T>,
    pub(crate) field: &'static str,
    pub(crate) kind: DateTimeKind,
    pub(crate) descending: bool,
}

impl<T: Model> DateTimesQuerySet<T> {
    #[must_use]
    pub fn order_desc(mut self, desc: bool) -> Self {
        self.descending = desc;
        self
    }

    pub fn resolve_column(&self) -> Result<&'static str, QueryError> {
        let model: &'static ModelSchema = T::SCHEMA;
        let field = model
            .field(self.field)
            .ok_or_else(|| QueryError::UnknownField {
                model: model.name,
                field: self.field.to_owned(),
            })?;
        if !matches!(field.ty, FieldType::Date | FieldType::DateTime) {
            return Err(QueryError::TypeMismatch {
                model: model.name,
                field: self.field.to_owned(),
                expected: FieldType::DateTime,
                actual: field.ty,
            });
        }
        Ok(field.column)
    }
}

/// Shared compile path for the three values builders. Validates the
/// column list, then delegates to `QuerySet::compile` and stamps the
/// projection onto the resulting [`SelectQuery`].
fn compile_values_select<T: Model>(
    mut qs: QuerySet<T>,
    cols: Vec<&'static str>,
) -> Result<SelectQuery, QueryError> {
    if cols.is_empty() {
        return Err(QueryError::EmptyValuesProjection);
    }
    let model: &'static ModelSchema = T::SCHEMA;
    let mut projection = Vec::with_capacity(cols.len());
    let mut joins: Vec<Join> = Vec::new();
    for col in &cols {
        if model.field_by_column(col).is_some() {
            projection.push(*col);
            continue;
        }
        let (span_joins, alias, column) = resolve_projected_span(model, col)?;
        for j in span_joins {
            if !joins.iter().any(|e| e.alias == j.alias) {
                joins.push(j);
            }
        }
        projection.push(intern_join_alias(&format!("{alias}.{column}"))?);
    }
    // A projection reads no related row, so `select_related` adds nothing,
    // but a written join or order may still read its alias.
    let mut related = mem::take(&mut qs.select_related);
    if let Some(head) = &mut qs.head_shape {
        related.truncate(mem::take(&mut head.select_related));
    }
    let mut q = qs.compile()?;
    project_every_branch(&mut q, &projection, &joins)?;
    // A name that is no relation was never read here either.
    if let Ok(related) = lower_select_related(model, &related) {
        crate::sql::keep_read_joins(&mut q, related);
    }
    Ok(q)
}

/// A projected `author__name`: its FK-chain JOINs, the alias holding the
/// column, and the column. The last segment names a column, as own ones do.
fn resolve_projected_span(
    model: &'static ModelSchema,
    col: &str,
) -> Result<(Vec<Join>, &'static str, &'static str), QueryError> {
    let unknown = |m: &'static ModelSchema| QueryError::UnknownField {
        model: m.name,
        field: col.to_owned(),
    };
    if !col.contains("__") {
        return Err(unknown(model));
    }
    let (joins, alias, current, term_i) =
        resolve_span_chain(model, col).map_err(|_| unknown(model))?;
    let segs: Vec<&str> = col.split("__").collect();
    if term_i + 1 != segs.len() {
        return Err(unknown(current));
    }
    let field = current
        .field_by_column(segs[term_i])
        .ok_or_else(|| unknown(current))?;
    Ok((joins, alias, field.column))
}

/// AND `on` onto `q` and onto each set-op branch, which has its own WHERE.
fn and_every_branch(q: &mut SelectQuery, on: &WhereExpr) {
    q.where_clause.push_and(on.clone());
    for branch in &mut q.compound {
        and_every_branch(&mut branch.query, on);
    }
}

/// Set `cols` on `q` and on each set-op branch that projects nothing,
/// so every branch of a union returns the same columns. Each one gets
/// the JOINs its related columns read, and drops its `select_related` columns.
fn project_every_branch(
    q: &mut SelectQuery,
    cols: &[&'static str],
    joins: &[Join],
) -> Result<(), QueryError> {
    // A join the caller wrote keeps its columns.
    let related = mem::take(&mut q.select_related);
    for j in q
        .joins
        .iter_mut()
        .filter(|j| related.contains(&joins::relation_path(j.alias)))
    {
        j.project.clear();
    }
    for j in joins {
        match q.joins.iter().find(|e| e.alias == j.alias) {
            Some(e) if !same_join(e, j) => return Err(duplicate_join_alias(j.alias)),
            Some(_) => {}
            None => q.joins.push(j.clone()),
        }
    }
    q.projection = Some(cols.to_vec());
    for branch in &mut q.compound {
        if branch.query.projection.is_none() {
            project_every_branch(&mut branch.query, cols, joins)?;
        }
    }
    Ok(())
}

/// Shared list-endpoint query-parameter helpers — one place that owns the
/// reserved-key skip list, `?ordering=` parsing and `?page_size=` clamping,
/// so `viewset::handle_list` and `template_views::ListView` cannot drift
/// apart.
pub mod list_params;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn too_deep_paths_fail_alone_and_are_not_kept() {
        let deep = "t1__a__a__a__a__a__a";
        assert!(matches!(
            intern_join_alias(deep),
            Err(QueryError::RelationPathTooDeep { max: 6, .. })
        ));
        let a = intern_join_alias("t1__b").unwrap();
        assert!(std::ptr::eq(a, intern_join_alias("t1__b").unwrap()));
        intern_join_alias("t1__a__a__a__a__a").expect("six hops still intern");
    }
}
