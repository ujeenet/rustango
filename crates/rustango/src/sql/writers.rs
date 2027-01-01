//! Dialect-agnostic SQL writers.
//!
//! Every backend's `compile_*` method routes through these helpers.
//! Quoting, placeholders, NULL casts and operator translation all go
//! through the [`Dialect`] held by [`Sql`], so there is no per-backend
//! fork.
//!
//! Syntax with no portable form — `ILIKE`, `IS DISTINCT FROM`, the
//! JSONB operators — is gated on [`Dialect::supports_op`]. A dialect
//! that says `false` gets a clear
//! [`SqlError::OpNotSupportedInDialect`] instead of wrong SQL.

use super::mysql::ByServer;
use crate::core::value_type;
use crate::query::DateTimeKind;
use crate::sql;
use rust_decimal::Decimal;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::mem;
use std::slice::Iter;
use std::time::Duration;
use std::vec::IntoIter;

use crate::core::{
    joins, AggFunc, AggregateExpr, AggregateQuery, Assignment, BinOp, BulkInsertQuery,
    BulkUpdateQuery, CaseBranch, ConflictClause, CountQuery, DeleteQuery, DerivedSource,
    DistinctMode, Expr, FieldSchema, FieldType, Filter, InsertQuery, JoinKind, JsonAs,
    JsonPathStep, ModelEntry, ModelSchema, Op, OrderItem, RelCorrelation, ScalarFn, SearchClause,
    SelectQuery, SetOp, SqlValue, SubqueryJoin, UpdateQuery, WhereExpr, WindowExpr, WindowFn,
    LIKE_ESCAPE_CLAUSE,
};

use super::{
    dialect, schema_alias, CompiledStatement, Dialect, DialectKind, ListBind, SchemaAliasError,
    SqlError,
};

#[cfg(feature = "jobs-postgres")]
pub(crate) mod queue;
#[cfg(feature = "_dynmodels")]
pub(crate) mod routines;

/// Where a FROM, JOIN or DML table name is qualified. A qualified table is
/// still exposed under its bare name, so `<table>.<column>` stays as it is.
#[derive(Clone, Copy)]
enum TableSchema<'a> {
    /// The connection's own: bare.
    Own,
    /// The dialect's temp-table schema, written as is.
    Temp(&'a str),
    /// A model's `schema = "…"`: a logical name the statement's names resolve.
    Logical(&'a str),
    /// A schema-mode tenant's runtime model: the task's tenant schema.
    #[cfg(feature = "_dynmodels")]
    Tenant,
}

/// The SQL buffer and bind list every writer appends to. It carries
/// the [`Dialect`], so helpers can ask for the right quoting,
/// placeholder and NULL cast without branching on the backend.
#[allow(clippy::struct_field_names)] // `sql.sql` reads naturally for builder calls
pub(super) struct Sql<'d> {
    pub d: &'d dyn Dialect,
    pub sql: String,
    pub params: Vec<SqlValue>,
    /// Open emission scopes, innermost last. A bare `Expr::Column`
    /// resolves against the top frame; `Expr::OuterRef` resolves
    /// against the one below it, the enclosing query.
    pub scope_stack: Vec<Scope>,
    /// `(scope depth, qualifier)` for bare columns: the one carrier for
    /// predicates, ORDER BY and `Expr::Column`. A nested query pushes a
    /// scope frame, so it never inherits it.
    pub qualifier: Option<(usize, Qualifier)>,
    /// Whether `Expr::Aggregate` is legal here. True only inside an
    /// aggregating query's projection, HAVING or ORDER BY, which are
    /// the places SQL accepts an aggregate call.
    pub aggregate_allowed: bool,
    /// Inside a total's argument or a group key, whose integers are signed
    /// 64 bits on every backend.
    in_number: bool,
    /// Set while writing a grouped aggregate's HAVING and ORDER BY over
    /// a derived table. See [`DerivedJoins`].
    pub derived_joins: Option<DerivedJoins>,
    /// Every join of the open queries, so the writer can type an aliased
    /// column and name it as its FROM does.
    joined: Vec<JoinedAlias>,
    /// Count the next SELECT body writes as its `__rustango_total` column.
    pub total: Option<CountQuery>,
    /// Children the next SELECT body counts as `__annotated_count`.
    pub child_count: Option<ChildCount>,
    /// The next SELECT body labels its qualified model columns with their
    /// bare names: SQLite matches a set operation's ORDER BY only to those.
    pub label_model_cols: bool,
    /// MySQL and MariaDB settings for this statement alone.
    statement_vars: Vec<StatementVar>,
    /// The UPDATE/DELETE target being written, if any.
    pub dml_target: Option<&'static str>,
    /// A FROM or JOIN item named [`Self::dml_target`] since the flag was last cleared.
    pub read_dml_target: bool,
    /// Scope depth whose reads of [`Self::dml_target`] go through a derived
    /// table (MySQL 1093 in an EXISTS).
    pub derive_dml_target: Option<usize>,
    /// Shallowest scope depth a correlated reference read since cleared.
    pub outer_reach: Option<usize>,
    /// Each temp table the statement names, repeats kept; see
    /// [`Self::write_model_table`].
    temps: Vec<&'static str>,
    /// Reused for labels built from parts, so each skips an allocation.
    scratch: String,
    /// Physical names for `schema = "…"`, read on the first one written.
    names: Option<super::SchemaNames>,
    /// The first schema name that had no physical name; `finish` fails on it.
    alias_error: Option<SchemaAliasError>,
    /// `(table, keys)` of the longest `IN` list bound one key per bind; past
    /// the bind cap, `finish` refuses it rather than leave it to the driver.
    in_list: Option<(&'static str, usize)>,
    /// See [`GroupKeys`]; `None` outside HAVING and ORDER BY.
    group_keys: Option<GroupKeys>,
    /// Binds spent on short `IN` lists; see [`Dialect::short_in_list`].
    short_in: usize,
    /// Set for DDL, which takes no binds: values go inline, and this holds
    /// why the first one could not.
    literals: Option<Option<&'static str>>,
    /// The names [`COLUMN_SLOT`]s stand for.
    columns: &'d [&'d str],
    /// The model whose columns open the result set; see [`super::compiled::LeadingColumns`].
    leading: Option<&'static ModelSchema>,
}

/// The FROM name of a correlated subquery over its enclosing query's
/// table, so the inner table does not hide the outer row.
const SELF_ALIAS: &str = "__rustango_self";

/// One open query: its model and the name its FROM exposes.
#[derive(Clone, Copy)]
pub(super) struct Scope {
    model: &'static ModelSchema,
    /// `model.table`, or [`SELF_ALIAS`] for a correlated subquery over
    /// the enclosing query's table.
    name: &'static str,
}

impl Scope {
    /// A scope that is not correlated to the one it sits in: a top-level
    /// query, a derived table, a set-operation branch.
    fn plain(model: &'static ModelSchema) -> Self {
        Self {
            model,
            name: model.table,
        }
    }

    /// `<table>` or `<table> AS <alias>`, as a FROM item.
    fn write_from(self, b: &mut Sql<'_>) {
        let alias = (self.name != self.model.table).then_some(self.name);
        b.write_model_table(self.model, alias);
    }
}

/// One join of an open query.
struct JoinedAlias {
    /// Scope depth of the query it belongs to.
    depth: usize,
    alias: &'static str,
    /// `None` for a derived table.
    target: Option<&'static ModelSchema>,
    /// The alias as written.
    name: Cow<'static, str>,
}

/// How a bare column of the current scope is written.
#[derive(Clone, Copy)]
pub(super) enum Qualifier {
    /// Inside a JOIN `ON`: every bare column is the joined alias's.
    Join(&'static str),
    /// A SELECT with joins: the base model's columns get its table.
    Base(&'static str),
}

/// The joins a grouped aggregate's derived table hides. An aliased
/// column on one of them reads the derived `"<table>"."<alias>__<col>"`,
/// but only at `depth`: a nested query pushes a scope frame and sees
/// its own aliases.
pub(super) struct DerivedJoins {
    depth: usize,
    table: &'static str,
    aliases: Vec<&'static str>,
}

/// The projected group expressions of the query whose HAVING and ORDER BY is
/// being written, each with its text there and its place in the select list.
pub(super) struct GroupKeys {
    depth: usize,
    keys: Vec<(Expr, String, usize)>,
}

/// `\u{1}<place>:<type>` is the column at that place of [`Sql::columns`].
#[cfg(feature = "_dynmodels")]
pub(crate) const COLUMN_SLOT: char = '\u{1}';

/// The name `column` stands for, when it is a [`COLUMN_SLOT`].
#[cfg_attr(not(feature = "_dynmodels"), allow(unused_variables))]
fn named<'a>(columns: &[&'a str], column: &'a str) -> &'a str {
    #[cfg(feature = "_dynmodels")]
    if let Some(slot) = column.strip_prefix(COLUMN_SLOT) {
        let place = slot.split_once(':').and_then(|(i, _)| i.parse().ok());
        let name = place.and_then(|i: usize| columns.get(i));
        return name.copied().unwrap_or(column);
    }
    column
}

/// The longest DDL expression: MySQL's own limit for a generated column.
#[cfg(feature = "_dynmodels")]
const MAX_INLINE: usize = 65_535;

/// The text buffer's first size: most statements fit, so it rarely regrows.
const SQL_CAPACITY: usize = 512;

impl<'d> Sql<'d> {
    pub(super) fn new(d: &'d dyn Dialect) -> Self {
        Self {
            d,
            sql: String::with_capacity(SQL_CAPACITY),
            params: Vec::new(),
            scope_stack: Vec::new(),
            qualifier: None,
            aggregate_allowed: false,
            in_number: false,
            derived_joins: None,
            group_keys: None,
            joined: Vec::new(),
            total: None,
            child_count: None,
            label_model_cols: false,
            statement_vars: Vec::new(),
            dml_target: None,
            read_dml_target: false,
            derive_dml_target: None,
            outer_reach: None,
            temps: Vec::new(),
            scratch: String::new(),
            names: None,
            alias_error: None,
            in_list: None,
            short_in: 0,
            literals: None,
            columns: &[],
            leading: None,
        }
    }

    pub(super) fn with_capacity(d: &'d dyn Dialect, cap: usize) -> Self {
        Self {
            d,
            sql: String::with_capacity(SQL_CAPACITY),
            params: Vec::with_capacity(cap),
            scope_stack: Vec::new(),
            qualifier: None,
            aggregate_allowed: false,
            in_number: false,
            derived_joins: None,
            group_keys: None,
            joined: Vec::new(),
            total: None,
            child_count: None,
            label_model_cols: false,
            statement_vars: Vec::new(),
            dml_target: None,
            read_dml_target: false,
            derive_dml_target: None,
            outer_reach: None,
            temps: Vec::new(),
            scratch: String::new(),
            names: None,
            alias_error: None,
            in_list: None,
            short_in: 0,
            literals: None,
            columns: &[],
            leading: None,
        }
    }

    /// A scope correlated to the innermost open one: aliased when both
    /// read the same table.
    fn correlated_scope(&self, model: &'static ModelSchema) -> Scope {
        match self.scope_stack.last() {
            Some(outer) if outer.name == model.table => Scope {
                model,
                name: SELF_ALIAS,
            },
            _ => Scope::plain(model),
        }
    }

    /// The innermost open scope, or `model`'s plain one when none is.
    fn scope_or(&self, model: &'static ModelSchema) -> Scope {
        self.scope_stack
            .last()
            .copied()
            .unwrap_or_else(|| Scope::plain(model))
    }

    /// The model of the innermost open scope.
    fn scope_model(&self) -> Option<&'static ModelSchema> {
        self.scope_stack.last().map(|s| s.model)
    }

    /// The model a bare column belongs to: the joined one inside a JOIN `ON`.
    fn column_model(&self) -> Option<&'static ModelSchema> {
        match self.qualifier() {
            Some(Qualifier::Join(alias)) => alias_model(self, alias),
            _ => self.scope_model(),
        }
    }

    /// The qualifier of the innermost open scope, if one is set.
    fn qualifier(&self) -> Option<Qualifier> {
        self.qualifier
            .filter(|(depth, _)| *depth == self.scope_stack.len())
            .map(|(_, q)| q)
    }

    /// The table or alias `column` is written under. `Base` only names
    /// the base model's own columns, so a joined-only one stays bare.
    fn qualify_alias(&self, column: &str) -> Option<Cow<'static, str>> {
        match self.qualifier()? {
            Qualifier::Join(a) => Some(self.alias_ref(a)),
            Qualifier::Base(t) => self
                .scope_model()
                .map_or(true, |m| m.field_by_column(column).is_some())
                .then_some(t.into()),
        }
    }

    /// A join's alias as written.
    fn write_alias(&mut self, alias: &str) {
        let name = self.alias_ref(alias).into_owned();
        self.write_ident(&name);
    }

    /// Open one join of the current query. PG cuts names past 63 bytes, so a
    /// long model alias is shortened. An alias that is also the FROM name of
    /// an enclosing query gets its own name, or it would hide the outer row.
    fn open_join(&mut self, alias: &'static str, target: Option<&'static ModelSchema>) {
        let depth = self.scope_stack.len();
        let (own, outer) = match self.scope_stack.split_last() {
            Some((own, outer)) => (Some(own), outer),
            None => (None, &[][..]),
        };
        let name = if own.is_some_and(|s| s.model.table == alias) {
            // The same name twice in one FROM: the database refuses it.
            own.map_or(alias, |s| s.name).into()
        } else if outer.iter().any(|s| s.name == alias) {
            format!("__rustango_j{}", self.joined.len()).into()
        } else if target.is_some() {
            joins::sql_label(alias)
        } else {
            alias.into()
        };
        self.joined.push(JoinedAlias {
            depth,
            alias,
            target,
            name,
        });
    }

    /// The `alias__col` label of a joined column, quoted. Built in a
    /// reused scratch buffer: a select-related list writes one per column.
    fn write_joined_label(&mut self, alias: &str, col: &str) {
        self.scratch.clear();
        joins::push_joined_key(&mut self.scratch, alias, col);
        let label = joins::sql_label(&self.scratch);
        self.d.push_quoted_ident(&mut self.sql, &label);
    }

    /// `alias` in an `<alias>.<col>` reference, as its FROM names it. The
    /// innermost query wins, as in SQL.
    fn alias_ref<'a>(&self, alias: &'a str) -> Cow<'a, str> {
        let current = self.scope_stack.len();
        for (i, scope) in self.scope_stack.iter().enumerate().rev() {
            let depth = i + 1;
            let mut joins = self.joined.iter().rev();
            if let Some(j) = joins.find(|j| j.depth == depth && j.alias == alias) {
                return j.name.clone();
            }
            if depth == current {
                if scope.model.table == alias {
                    return scope.name.into();
                }
            } else if scope.name == alias {
                break;
            }
        }
        alias.into()
    }

    /// Run `f` with `q` as this scope's qualifier.
    fn with_qualifier<R>(&mut self, q: Option<Qualifier>, f: impl FnOnce(&mut Self) -> R) -> R {
        let depth = self.scope_stack.len();
        let prior = mem::replace(&mut self.qualifier, q.map(|q| (depth, q)));
        let r = f(self);
        self.qualifier = prior;
        r
    }

    /// Append a quoted identifier using the dialect's quoting rules.
    pub(super) fn write_ident(&mut self, name: &str) {
        self.d
            .push_quoted_ident(&mut self.sql, named(self.columns, name));
    }

    /// Inline values: record that the text is past [`MAX_INLINE`].
    fn too_long(&mut self) -> bool {
        #[cfg(feature = "_dynmodels")]
        if let Some(why) = &mut self.literals {
            if self.sql.len() > MAX_INLINE {
                why.get_or_insert("the SQL of it is too long");
                return true;
            }
        }
        false
    }

    /// The physical name of a model's logical `schema = "…"` under the
    /// statement's schema names. A name that cannot be given fails the build.
    fn write_physical_schema(&mut self, logical: &str) {
        let names = self.names.get_or_insert_with(schema_alias::current_names);
        match names.physical(logical) {
            Ok(physical) => {
                let physical = physical.to_owned();
                self.write_ident(&physical);
            }
            Err(e) => {
                self.alias_error.get_or_insert(e);
                self.write_ident(logical);
            }
        }
    }

    /// A column of the current scope, under its qualifier if one is set.
    fn write_scope_col(&mut self, col: &str) {
        let table = self.qualify_alias(col);
        let table = table.as_deref().map(|t| named(self.columns, t));
        let col = named(self.columns, col);
        push_qualified(self.d, &mut self.sql, table, col);
    }

    /// [`Self::write_ident`] for a table a query reads: every FROM and JOIN
    /// item goes through here, so MySQL knows which subqueries hit 1093.
    /// `alias` is written as ` AS <alias>`.
    fn write_table(&mut self, name: &str, alias: Option<&str>) {
        self.write_table_in(TableSchema::Own, name, alias);
    }

    /// [`Self::write_table`] for `model`'s table, temp and aliased tables included.
    fn write_model_table(&mut self, model: &'static ModelSchema, alias: Option<&str>) {
        let schema = self.schema_of(model);
        self.write_table_in(schema, model.table, alias);
        self.write_shape(model);
    }

    /// See [`ModelSchema::shape`].
    fn write_shape(&mut self, model: &'static ModelSchema) {
        if let Some(shape) = model.shape {
            self.sql.push_str(" /*");
            self.sql.push_str(shape);
            self.sql.push_str("*/");
        }
    }

    /// `model`'s table as an INSERT, UPDATE or DELETE target: every write
    /// goes through here, so a shared name's rows stay read-only.
    pub(super) fn write_model_target(&mut self, model: &'static ModelSchema) {
        let schema = self.schema_of(model);
        if let TableSchema::Logical(logical) = schema {
            if let Err(e) = schema_alias::refuse_shared_write(logical) {
                self.alias_error.get_or_insert(e);
            }
        }
        self.write_in(schema, model.table);
        self.write_shape(model);
    }

    /// The one place a model's table name is resolved: a temp table is
    /// recorded on the statement, for the binder's connection check, and
    /// qualified where the dialect can, so on any other connection it is
    /// an error, never a real table of the same name. A `schema = "…"`
    /// model is qualified with its physical schema.
    fn schema_of(&mut self, model: &'static ModelSchema) -> TableSchema<'static> {
        if !model.temporary {
            #[cfg(feature = "_dynmodels")]
            if model.table_schema == Some(schema_alias::TENANT_SCHEMA_MARK) {
                return TableSchema::Tenant;
            }
            return model
                .table_schema
                .map_or(TableSchema::Own, TableSchema::Logical);
        }
        self.temps.push(model.table);
        self.d
            .temp_schema()
            .map_or(TableSchema::Own, TableSchema::Temp)
    }

    /// `name`, under `schema`.
    fn write_in(&mut self, schema: TableSchema<'_>, name: &str) {
        match schema {
            TableSchema::Own => {}
            TableSchema::Temp(schema) => {
                self.write_ident(schema);
                self.sql.push('.');
            }
            TableSchema::Logical(logical) => {
                self.write_physical_schema(logical);
                self.sql.push('.');
            }
            // Never bare: a dropped tenant table must not fall through to `public`.
            #[cfg(feature = "_dynmodels")]
            TableSchema::Tenant => match schema_alias::running_tenant_schema() {
                Some(schema) => {
                    self.write_ident(&schema);
                    self.sql.push('.');
                }
                None => {
                    self.alias_error
                        .get_or_insert(SchemaAliasError::Unsupported {
                            logical: format!("the tenant schema of the runtime table {name}"),
                            reason: "this connection names no schema-mode tenant: run the query \
                                     on the tenant's pool, or in a transaction of it",
                        });
                }
            },
        }
        self.write_ident(name);
    }

    fn write_table_in(&mut self, schema: TableSchema<'_>, name: &str, alias: Option<&str>) {
        let target = self.dml_target == Some(name);
        // A correlated derived table fails on MariaDB; a derived target does not.
        let derive = target && self.derive_dml_target == Some(self.scope_stack.len());
        self.read_dml_target |= target && !derive;
        if derive {
            self.sql.push_str("(SELECT * FROM ");
            self.write_in(schema, name);
            self.sql.push(')');
        } else {
            self.write_in(schema, name);
        }
        if let Some(alias) = alias.or(derive.then_some(name)) {
            self.sql.push_str(" AS ");
            self.write_ident(alias);
        }
    }

    /// Note a correlated read of the query at scope depth `depth`.
    fn read_outer(&mut self, depth: usize) {
        self.outer_reach = Some(self.outer_reach.map_or(depth, |d| d.min(depth)));
    }

    /// Run `f`, a subquery of the write whose FROM sits at scope depth
    /// `depth`, reading the target through a derived table where the dialect
    /// needs it (1093). Only directly under the write: MySQL rebuilds a
    /// deeper one per row and sees its own writes, so that one stays a 1093.
    fn with_derived_dml_target<R>(&mut self, depth: usize, f: impl FnOnce(&mut Self) -> R) -> R {
        let direct = self.scope_stack.len() == 1;
        let needs =
            direct && self.dml_target.is_some() && self.d.in_subquery_limit_needs_derived_table();
        let outer = self.derive_dml_target;
        if needs {
            self.derive_dml_target = Some(depth);
        }
        let r = f(self);
        self.derive_dml_target = outer;
        r
    }

    /// Add `value` to the bind list and write its placeholder.
    ///
    /// On Postgres it also writes a `::TYPE` cast (from
    /// [`Dialect::null_cast`]) in three cases: a `NULL`, which would
    /// otherwise have no type, a [`SqlValue::RangeLiteral`], which
    /// binds as text and which PG will not cast to a range type on its
    /// own in `INSERT` or `UPDATE SET`, and an empty [`SqlValue::Array`],
    /// which binds as `int4[]`. A [`BindCast::Always`] is written for
    /// every value.
    pub(super) fn push_param_typed(&mut self, value: SqlValue, cast: Option<BindCast>) {
        let untyped = match &value {
            SqlValue::Null | SqlValue::RangeLiteral(_) => true,
            SqlValue::Array(items) => items.is_empty(),
            _ => false,
        };
        self.write_bind(value);
        let ty = match cast {
            Some(BindCast::Always(ty)) => Some(ty),
            Some(BindCast::Untyped(ty)) if untyped => Some(ty),
            _ => None,
        };
        if let Some(ty) = ty {
            self.sql.push_str("::");
            self.sql.push_str(ty);
        }
    }

    /// Add `value` to the bind list and return its placeholder, which
    /// a JSON or Decimal value gets wrapped in by the dialect.
    pub(super) fn bind(&mut self, value: SqlValue) -> String {
        let start = self.sql.len();
        self.write_bind(value);
        self.sql.split_off(start)
    }

    /// [`Self::bind`], with the cast [`Self::push_param_typed`] gives it.
    fn bind_typed(&mut self, value: SqlValue, cast: Option<BindCast>) -> String {
        let start = self.sql.len();
        self.push_param_typed(value, cast);
        self.sql.split_off(start)
    }

    /// [`Self::bind`], written straight into the buffer.
    fn write_bind(&mut self, value: SqlValue) {
        let wrap: Option<fn(&dyn Dialect, &mut String, &str)> = match value {
            SqlValue::Json(_) => Some(|d, s, p| d.write_json_param(s, p)),
            SqlValue::Decimal(_) => Some(|d, s, p| d.write_decimal_param(s, p)),
            _ => None,
        };
        if wrap.is_none() && self.literals.is_none() {
            self.params.push(value);
            self.d.push_placeholder(&mut self.sql, self.params.len());
            return;
        }
        let p = self.bind_bare(value);
        match wrap {
            None => self.sql.push_str(&p),
            Some(wrap) => wrap(self.d, &mut self.sql, &p),
        }
    }

    /// Add `value` to the bind list and return its bare placeholder, or its
    /// text when values go inline.
    pub(super) fn bind_bare(&mut self, value: SqlValue) -> String {
        if let Some(refused) = &mut self.literals {
            match super::literal::write(self.d, &value) {
                Ok(text) => return text,
                Err(why) => {
                    refused.get_or_insert(why);
                }
            }
        }
        self.params.push(value);
        self.d.placeholder(self.params.len())
    }

    /// [`Self::push_param_typed`] with no cast, for values whose
    /// column type the writer cannot work out.
    pub(super) fn push_param(&mut self, value: SqlValue) {
        self.push_param_typed(value, None);
    }

    /// Run this statement alone under `var`.
    fn set_statement_var(&mut self, var: StatementVar) {
        if !self.statement_vars.contains(&var) {
            self.statement_vars.push(var);
        }
    }

    /// Bound how long this statement waits for a table another session keeps.
    fn limit_table_lock_wait(&mut self, limit: Option<Duration>) -> Result<(), SqlError> {
        let Some(limit) = limit else {
            return Ok(());
        };
        match self.d.kind() {
            DialectKind::Mysql => {
                // Whole seconds, rounded up: 0 would be raised to 1 with a warning.
                let secs = crate::core::clock::ceil_secs(limit).clamp(1, LOCK_WAIT_MAX_SECS);
                self.set_statement_var(StatementVar::both("lock_wait_timeout", secs));
                self.set_statement_var(StatementVar {
                    mysql: None,
                    mariadb: format!("innodb_lock_wait_timeout={secs}"),
                });
                Ok(())
            }
            // The one lock is the file's, taken when the transaction begins.
            DialectKind::Sqlite => Ok(()),
            DialectKind::Postgres => Err(SqlError::FeatureNotSupportedInDialect {
                feature: "a table lock wait limit on one statement (`table_lock_wait`)",
                dialect: self.d.name(),
            }),
        }
    }

    /// Bound how long this statement runs; see `SelectQuery::run_time_limit`.
    fn limit_run_time(&mut self, limit: Option<Duration>) {
        if let Some(limit) = limit.filter(|_| self.d.kind() == DialectKind::Mysql) {
            self.set_statement_var(StatementVar::run_time(limit));
        }
    }

    /// # Errors
    /// [`SqlError::ValueNotSupportedInDialect`] for a bind the dialect
    /// cannot take, as [`super::BindParams::check`] decides.
    pub(super) fn finish(mut self) -> Result<CompiledStatement, SqlError> {
        if let Some(e) = self.alias_error.take() {
            return Err(e.into());
        }
        self.check_in_list()?;
        let params = super::BindParams::check(self.d, mem::take(&mut self.params))?
            .naming(mem::take(&mut self.temps));
        if !self.statement_vars.is_empty() {
            // A statement-level hint: it covers every block of the statement.
            let start = self.sql.len() - self.sql.trim_start_matches('(').len();
            let kw = ["SELECT", "INSERT", "UPDATE", "DELETE"]
                .into_iter()
                .find(|kw| self.sql[start..].starts_with(kw));
            if let Some(kw) = kw {
                let at = start + kw.len();
                let hints = statement_vars_hints(&self.statement_vars);
                // MySQL reads only the first comment, so join an index hint's.
                if self.sql[at..].starts_with(HINT_OPEN) {
                    self.sql
                        .insert_str(at + HINT_OPEN.len(), &format!("{hints} "));
                } else if !hints.is_empty() {
                    self.sql.insert_str(at, &format!("{HINT_OPEN}{hints} */"));
                }
                // MariaDB ignores the hint and takes SET STATEMENT.
                self.sql
                    .insert_str(0, &statement_vars_prefix(&self.statement_vars));
            }
        }
        Ok(CompiledStatement {
            sql: self.sql,
            params,
            leading: self.leading.map(super::compiled::LeadingColumns::new),
        })
    }
}

impl Sql<'_> {
    /// An `IN` list cannot be split here: one that takes the statement past
    /// the bind cap is refused, where the driver would only fail.
    fn check_in_list(&self) -> Result<(), SqlError> {
        let max = self.d.max_bind_params();
        let Some((table, keys)) = self.in_list else {
            return Ok(());
        };
        let others = self.params.len() - keys;
        if self.params.len() > max && others < max {
            return Err(SqlError::InListUnsplittable {
                table,
                keys,
                max: max - others,
            });
        }
        Ok(())
    }
}

/// A server setting for one statement.
#[derive(Clone, PartialEq, Eq)]
struct StatementVar {
    /// MySQL's optimizer hint; `None` where it has none.
    mysql: Option<String>,
    /// MariaDB's `name=value` in `SET STATEMENT`.
    mariadb: String,
}

impl StatementVar {
    /// A setting both servers know by the same name.
    fn both(name: &str, value: u64) -> Self {
        Self {
            mysql: Some(format!("SET_VAR({name} = {value})")),
            mariadb: format!("{name}={value}"),
        }
    }

    /// Lifts MySQL's 1024-byte `GROUP_CONCAT` cap (1 MiB on MariaDB).
    fn group_concat_cap() -> Self {
        Self::both("group_concat_max_len", 4_294_967_295)
    }

    /// Stops a SELECT after `limit`: whole milliseconds on MySQL, rounded up,
    /// as 0 means no limit on both servers.
    fn run_time(limit: Duration) -> Self {
        let us = limit.as_micros().clamp(1, RUN_TIME_MAX.as_micros());
        Self {
            mysql: Some(format!("MAX_EXECUTION_TIME({})", us.div_ceil(1_000))),
            mariadb: format!(
                "max_statement_time={}.{:06}",
                us / 1_000_000,
                us % 1_000_000
            ),
        }
    }
}

/// The longest run-time limit both servers take: MySQL counts milliseconds in 32 bits.
const RUN_TIME_MAX: Duration = Duration::from_secs(4_000_000);

/// The most MySQL takes for `lock_wait_timeout`: a year.
const LOCK_WAIT_MAX_SECS: u64 = 31_536_000;

/// Opens MySQL's hint comment, right after a statement's first keyword.
const HINT_OPEN: &str = " /*+ ";

/// The hints MySQL has for `vars`. MariaDB ignores them.
fn statement_vars_hints(vars: &[StatementVar]) -> String {
    let hints: Vec<&str> = vars.iter().filter_map(|v| v.mysql.as_deref()).collect();
    hints.join(" ")
}

/// [`SelectQuery::index_hint`] behind the `SELECT` of the block that reads `table`.
fn write_index_hint(b: &mut Sql<'_>, query: &SelectQuery, table: &str) {
    if let Some(index) = query
        .index_hint
        .filter(|_| b.d.kind() == DialectKind::Mysql)
    {
        let _ = write!(b.sql, "{HINT_OPEN}INDEX({table} {index}) */");
    }
}

/// What a statement with `vars` starts with: MariaDB's `SET STATEMENT`.
fn statement_vars_prefix(vars: &[StatementVar]) -> String {
    let vars: Vec<&str> = vars.iter().map(|v| v.mariadb.as_str()).collect();
    let mut sql = String::new();
    ByServer {
        mysql: "",
        mariadb: &format!("SET STATEMENT {} FOR", vars.join(", ")),
    }
    .write(&mut sql);
    sql.push(' ');
    sql
}

/// `sql` split behind its [`statement_vars_prefix`], empty when it has none.
/// That must stay first, so an `EXPLAIN` goes in between.
pub(crate) fn split_statement_vars(sql: &str) -> (&str, &str) {
    let end = " FOR */ ";
    let at = sql
        .starts_with("/*!80000  */ /*M! SET STATEMENT ")
        .then(|| sql.find(end))
        .flatten();
    sql.split_at(at.map_or(0, |at| at + end.len()))
}

/// The `::TYPE` a bind for a column gets on Postgres.
#[derive(Clone, Copy)]
pub(super) enum BindCast {
    /// Only a `NULL`, range literal or empty array: they bind without a usable type.
    Untyped(&'static str),
    /// Every value: a text bind would pick `text = text`, not `citext = citext`.
    Always(&'static str),
}

/// Look up a column's bind cast. Postgres needs one; other dialects
/// get `None`.
pub(super) fn null_cast_for(
    d: &dyn Dialect,
    model: &ModelSchema,
    column: &str,
) -> Option<BindCast> {
    let field = model.field_by_column(column)?;
    if field.case_insensitive && field.ty == FieldType::String {
        if let Some(ty) = d.ci_text_bind_cast() {
            return Some(BindCast::Always(ty));
        }
    }
    d.null_cast(field.ty).map(BindCast::Untyped)
}

/// Each column's [`null_cast_for`], looked up once per statement, not per row.
fn null_casts(d: &dyn Dialect, model: &ModelSchema, columns: &[&str]) -> Vec<Option<BindCast>> {
    columns.iter().map(|c| null_cast_for(d, model, c)).collect()
}

/// A write query whose bind values [`split_values`] can take out.
pub(crate) trait BindValues: Clone {
    type Values: ?Sized + ToOwned<Owned: Default>;
    fn values(&self) -> &Self::Values;
    fn values_mut(&mut self) -> &mut <Self::Values as ToOwned>::Owned;
}

impl BindValues for InsertQuery {
    type Values = [SqlValue];
    fn values(&self) -> &[SqlValue] {
        &self.values
    }
    fn values_mut(&mut self) -> &mut Vec<SqlValue> {
        &mut self.values
    }
}

impl BindValues for BulkInsertQuery {
    type Values = [Vec<SqlValue>];
    fn values(&self) -> &[Vec<SqlValue>] {
        &self.rows
    }
    fn values_mut(&mut self) -> &mut Vec<Vec<SqlValue>> {
        &mut self.rows
    }
}

impl BindValues for BulkUpdateQuery {
    type Values = [Vec<SqlValue>];
    fn values(&self) -> &[Vec<SqlValue>] {
        &self.rows
    }
    fn values_mut(&mut self) -> &mut Vec<Vec<SqlValue>> {
        &mut self.rows
    }
}

/// `query` and its bind values apart: moved out of an owned query (which
/// is left without them), borrowed from a borrowed one.
pub(crate) fn split_values<Q: BindValues>(query: Cow<'_, Q>) -> (Cow<'_, Q>, Cow<'_, Q::Values>) {
    match query {
        Cow::Borrowed(q) => (Cow::Borrowed(q), Cow::Borrowed(q.values())),
        Cow::Owned(mut q) => {
            let values = mem::take(q.values_mut());
            (Cow::Owned(q), Cow::Owned(values))
        }
    }
}

/// One row's bind values: cloned when borrowed, moved when owned, so
/// compiling an owned query copies no value.
pub(super) enum Values<'a> {
    Borrowed(Iter<'a, SqlValue>),
    Owned(IntoIter<SqlValue>),
}

impl<'a> From<Cow<'a, [SqlValue]>> for Values<'a> {
    fn from(values: Cow<'a, [SqlValue]>) -> Self {
        match values {
            Cow::Borrowed(v) => Self::Borrowed(v.iter()),
            Cow::Owned(v) => Self::Owned(v.into_iter()),
        }
    }
}

impl Iterator for Values<'_> {
    type Item = SqlValue;
    fn next(&mut self) -> Option<SqlValue> {
        match self {
            Self::Borrowed(it) => it.next().cloned(),
            Self::Owned(it) => it.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Borrowed(it) => it.size_hint(),
            Self::Owned(it) => it.size_hint(),
        }
    }
}

impl ExactSizeIterator for Values<'_> {}

/// [`Values`] for every row of a multi-row query.
pub(super) enum ValueRows<'a> {
    Borrowed(Iter<'a, Vec<SqlValue>>),
    Owned(IntoIter<Vec<SqlValue>>),
}

impl<'a> From<Cow<'a, [Vec<SqlValue>]>> for ValueRows<'a> {
    fn from(rows: Cow<'a, [Vec<SqlValue>]>) -> Self {
        match rows {
            Cow::Borrowed(r) => Self::Borrowed(r.iter()),
            Cow::Owned(r) => Self::Owned(r.into_iter()),
        }
    }
}

impl<'a> Iterator for ValueRows<'a> {
    type Item = Values<'a>;
    fn next(&mut self) -> Option<Values<'a>> {
        match self {
            Self::Borrowed(it) => it.next().map(|r| Values::Borrowed(r.iter())),
            Self::Owned(it) => it.next().map(|r| Values::Owned(r.into_iter())),
        }
    }
}

/// SQL has no `IN ()`: an empty `IN` matches no row, an empty `NOT IN` every row.
fn write_empty_in(b: &mut Sql<'_>, op: Op) {
    b.sql.push_str(if matches!(op, Op::NotIn) {
        "1 = 1"
    } else {
        "1 = 0"
    });
}

/// The right side of `IN` / `NOT IN`. A list of one bindable type is one
/// bind where the dialect has a form for it (`= ANY($1)`, a JSON array), so
/// every list length shares one statement; NULLs keep the same meaning.
/// A short list may be padded plain binds: [`Dialect::short_in_list`].
fn write_in_list(
    b: &mut Sql<'_>,
    op: Op,
    elements: &[SqlValue],
    cast: Option<BindCast>,
    lhs: Option<FieldType>,
) {
    let negated = matches!(op, Op::NotIn);
    match list_bind(b.d, elements) {
        Some(ListBind::Array) => {
            b.sql.push_str(if negated { " <> ALL(" } else { " = ANY(" });
            // A cached statement keeps the array type it was first bound
            // with, and every int list shares this text: bind them as int8[].
            let widened = elements.iter().map(|e| match e {
                SqlValue::I16(n) => SqlValue::I64(i64::from(*n)),
                SqlValue::I32(n) => SqlValue::I64(i64::from(*n)),
                other => other.clone(),
            });
            b.write_bind(SqlValue::Array(widened.collect()));
            if let Some(BindCast::Always(ty)) = cast {
                b.sql.push_str("::");
                b.sql.push_str(ty);
                b.sql.push_str("[]");
            }
            b.sql.push(')');
        }
        Some(ListBind::Json) => {
            let room = b.d.max_bind_params().saturating_sub(b.params.len());
            let short = b.d.short_in_list(elements.len(), b.short_in);
            if let Some(len) = short.filter(|len| *len <= room) {
                b.short_in += len;
                b.sql.push_str(if negated { " NOT IN (" } else { " IN (" });
                // A repeated value changes neither `IN` nor `NOT IN`.
                let last = elements.last().into_iter().cycle();
                for (i, elem) in elements.iter().chain(last).take(len).enumerate() {
                    if i > 0 {
                        b.sql.push_str(", ");
                    }
                    b.write_bind(elem.clone());
                }
                b.sql.push(')');
                return;
            }
            let numeric = !matches!(elements[0], SqlValue::String(_) | SqlValue::Uuid(_));
            let p = b.bind(SqlValue::String(json_list(elements)));
            b.d.write_in_json(&mut b.sql, &p, numeric, negated, lhs);
        }
        None => {
            // One bind per key: exact duplicates would only spend binds.
            let mut keys = 0;
            b.sql.push_str(if negated { " NOT IN (" } else { " IN (" });
            for (elem, first) in elements.iter().zip(firsts(elements)) {
                if !first {
                    continue;
                }
                if keys > 0 {
                    b.sql.push_str(", ");
                }
                b.push_param_typed(elem.clone(), cast);
                keys += 1;
            }
            b.sql.push(')');
            if b.in_list.is_none_or(|(_, k)| k < keys) {
                // Every statement writer opens a scope; this names a list without one.
                let table = b.scope_model().map_or("(no model)", |m| m.table);
                b.in_list = Some((table, keys));
            }
        }
    }
}

/// How `d` binds `elements` as one value: all one type it takes, with no
/// NULL (an array or JSON list would drop it).
fn list_bind(d: &dyn Dialect, elements: &[SqlValue]) -> Option<ListBind> {
    let first = elements.first()?;
    let same = elements
        .iter()
        .all(|e| mem::discriminant(e) == mem::discriminant(first));
    match d.list_bind(first).filter(|_| same)? {
        ListBind::Json if json_item(first).is_none() => None,
        bind => Some(bind),
    }
}

/// One key per distinct value: `I32(1)` and `I64(1)` name the same row.
/// Common key types borrow; the rest fall back to their `Debug` text.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) enum DedupeKey<'a> {
    Int(i64),
    Bool(bool),
    Text(&'a str),
    Uuid(uuid::Uuid),
    DateTime(chrono::DateTime<chrono::Utc>),
    Date(chrono::NaiveDate),
    Time(chrono::NaiveTime),
    Other(String),
}

pub(crate) fn dedupe_key(k: &SqlValue) -> DedupeKey<'_> {
    match k {
        SqlValue::I16(n) => DedupeKey::Int(i64::from(*n)),
        SqlValue::I32(n) => DedupeKey::Int(i64::from(*n)),
        SqlValue::I64(n) => DedupeKey::Int(*n),
        SqlValue::Bool(v) => DedupeKey::Bool(*v),
        SqlValue::String(s) => DedupeKey::Text(s),
        SqlValue::Uuid(u) => DedupeKey::Uuid(*u),
        SqlValue::DateTime(t) => DedupeKey::DateTime(*t),
        SqlValue::Date(d) => DedupeKey::Date(*d),
        SqlValue::Time(t) => DedupeKey::Time(*t),
        other => DedupeKey::Other(format!("{other:?}")),
    }
}

/// Whether each of `keys` is the first with its value.
pub(crate) fn firsts(keys: &[SqlValue]) -> impl Iterator<Item = bool> + '_ {
    let mut seen = HashSet::with_capacity(keys.len());
    keys.iter().map(move |k| seen.insert(dedupe_key(k)))
}

/// `items` without later repeats of their `keys`, by [`dedupe_key`].
pub(crate) fn dedupe_by<T>(items: Vec<T>, keys: &[SqlValue]) -> Vec<T> {
    let keep: Vec<bool> = firsts(keys).collect();
    keep_where(items, keep)
}

/// `keys` without later repeats, by [`dedupe_key`].
pub(crate) fn dedupe(keys: Vec<SqlValue>) -> Vec<SqlValue> {
    let keep: Vec<bool> = firsts(&keys).collect();
    keep_where(keys, keep)
}

fn keep_where<T>(items: Vec<T>, keep: Vec<bool>) -> Vec<T> {
    items
        .into_iter()
        .zip(keep)
        .filter_map(|(item, keep)| keep.then_some(item))
        .collect()
}

/// The binds an `IN` list over `elements` needs on `d`; a short one takes
/// more only where they are free.
pub(crate) fn in_list_binds(d: &dyn Dialect, elements: &[SqlValue]) -> usize {
    if list_bind(d, elements).is_some() {
        1
    } else {
        elements.len()
    }
}

/// `elements` (all [`json_item`]s) as one JSON array text.
fn json_list(elements: &[SqlValue]) -> String {
    Value::Array(elements.iter().filter_map(json_item).collect()).to_string()
}

/// One list element as JSON; a bool is `1`/`0`, as stored. `None` for a
/// type no JSON list carries.
fn json_item(e: &SqlValue) -> Option<Value> {
    use serde_json::Value as J;
    Some(match e {
        SqlValue::I16(n) => J::from(*n),
        SqlValue::I32(n) => J::from(*n),
        SqlValue::I64(n) => J::from(*n),
        SqlValue::Bool(v) => J::from(u8::from(*v)),
        SqlValue::String(s) => J::from(s.as_str()),
        SqlValue::Uuid(u) => J::from(u.hyphenated().to_string()),
        _ => return None,
    })
}

/// `INSERT INTO <target> (cols) SELECT …`. The SELECT is written as a
/// nested one, so it never widens its select list past `cols`.
pub(super) fn write_insert_select(
    b: &mut Sql<'_>,
    query: &crate::core::InsertSelectQuery,
) -> Result<(), SqlError> {
    if query.columns.is_empty() {
        return Err(SqlError::EmptyInsert);
    }
    if let Some(projection) = &query.source.projection {
        let values = projection.len()
            + query.source.computed.len()
            + query
                .source
                .joins
                .iter()
                .map(|j| j.project.len())
                .sum::<usize>();
        if values != query.columns.len() {
            return Err(SqlError::InsertShapeMismatch {
                columns: query.columns.len(),
                values,
            });
        }
    }
    write_insert_head(b, query.model, &query.columns);
    b.scope_stack.push(Scope::plain(query.model));
    let r = write_select(b, &query.source);
    b.scope_stack.pop();
    r
}

/// `INSERT INTO <target> (<columns>) `
fn write_insert_head(b: &mut Sql<'_>, target: &'static ModelSchema, columns: &[&str]) {
    b.sql.push_str("INSERT INTO ");
    b.write_model_target(target);
    b.sql.push_str(" (");
    for (i, column) in columns.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        b.write_ident(column);
    }
    b.sql.push_str(") ");
}

// ---- SELECT ----

/// A SELECT that may correlate to the enclosing query through `OuterRef`.
pub(super) fn write_select(b: &mut Sql<'_>, query: &SelectQuery) -> Result<(), SqlError> {
    let scope = b.correlated_scope(query.model);
    // Only the outermost SELECT may widen its select list.
    let top_level = b.scope_stack.is_empty();
    write_select_as(b, query, scope, top_level)
}

/// A derived-table SELECT, which cannot see the query it feeds.
fn write_derived_select(b: &mut Sql<'_>, query: &SelectQuery) -> Result<(), SqlError> {
    write_select_as(b, query, Scope::plain(query.model), false)
}

fn write_select_as(
    b: &mut Sql<'_>,
    query: &SelectQuery,
    scope: Scope,
    order_helpers: bool,
) -> Result<(), SqlError> {
    b.limit_run_time(query.run_time_limit);
    b.scope_stack.push(scope);
    let result = if query.compound.is_empty() {
        write_select_inner(b, query, order_helpers)
    } else {
        write_compound_select(b, query)
    };
    b.scope_stack.pop();
    result
}

/// A compound SELECT plus a `__rustango_total` column. The set operation
/// becomes a derived table, so the count covers every branch before LIMIT.
pub(super) fn write_compound_with_total(
    b: &mut Sql<'_>,
    query: &SelectQuery,
) -> Result<(), SqlError> {
    let merged = SelectQuery {
        compound_order_by: Vec::new(),
        compound_limit: None,
        compound_offset: None,
        lock_mode: None,
        ..query.clone()
    };
    let extra = order_cols_outside_projection(query);
    if !extra.is_empty() {
        return write_compound_ordered_outside(b, query, &extra, true);
    }
    b.sql.push_str("SELECT ");
    b.write_ident("__rustango_page");
    b.sql.push_str(".*, COUNT(*) OVER () AS ");
    b.write_ident("__rustango_total");
    b.sql.push_str(" FROM (");
    write_select(b, &merged)?;
    b.sql.push_str(") AS ");
    b.write_ident("__rustango_page");
    write_order_limit_offset(
        b,
        &query.compound_order_by,
        query.compound_limit,
        query.compound_offset,
    )
}

/// A DISTINCT SELECT plus a `__rustango_total` column. `COUNT(*) OVER ()`
/// runs before DISTINCT, so the total is a counting subquery instead.
pub(super) fn write_distinct_with_total(
    b: &mut Sql<'_>,
    query: &SelectQuery,
) -> Result<(), SqlError> {
    b.total = Some(CountQuery::from_select(SelectQuery {
        limit: None,
        offset: None,
        lock_mode: None,
        ..query.clone()
    }));
    write_select(b, query)
}

/// Emit a compound SELECT (`UNION`, `INTERSECT`, `EXCEPT`):
///
/// ```text
/// (SELECT … this query …)
/// UNION [ALL] | INTERSECT | EXCEPT
/// (SELECT … branch_1 …)
/// …
/// ORDER BY …    -- outer order_by, applied AFTER the union/intersect/except
/// LIMIT N
/// OFFSET M
/// FOR UPDATE …  -- outer lock_mode
/// ```
///
/// A branch with its own `ORDER BY` or `LIMIT` is wrapped in parens,
/// so those clauses stay inside that branch. The outer query's
/// `compound_*` clauses and `lock_mode` come after the last branch
/// and apply to the merged result.
///
/// The outer query is itself the first branch, so its `where_clause`,
/// `joins` and `search` apply only to that branch.
///
/// The chain reads left to right on every backend: PG and MySQL bind
/// INTERSECT tighter, so the chain before an INTERSECT that follows
/// another operator is wrapped as `SELECT * FROM (…) AS __rustango_lN`
/// (see [`write_select_from_derived`]).
fn write_compound_select(b: &mut Sql<'_>, query: &SelectQuery) -> Result<(), SqlError> {
    let extra = order_cols_outside_projection(query);
    if !extra.is_empty() {
        return write_compound_ordered_outside(b, query, &extra, false);
    }
    // The first branch is the outer query itself. Its order_by /
    // limit / offset were set before the first `.union()`, so they
    // belong to this branch; the merged-result versions live in
    // `compound_order_by` and friends and emit after the last branch.
    // The copy clears `compound` and `lock_mode`, which belong to the
    // whole statement.
    //
    // A branch that has its own ORDER BY or LIMIT is wrapped as
    // `SELECT * FROM (<branch>) AS __rustango_bN` to keep those
    // clauses local. The alias is required: MySQL rejects a derived
    // table without one, and SQLite's grammar forbids bare parens
    // around a select-core. The head takes `__rustango_b0`.
    // No `..`: a new SelectQuery field must say which side it is on.
    let SelectQuery {
        model,
        where_clause,
        search,
        joins,
        subquery_joins,
        order_by,
        limit,
        offset,
        lock_mode: _,
        compound: _,
        projection,
        distinct,
        compound_order_by: _,
        compound_limit: _,
        compound_offset: _,
        select_related: _,
        run_time_limit: _,
        computed,
        index_hint,
    } = query;
    let head = SelectQuery {
        where_clause: where_clause.clone(),
        search: search.clone(),
        joins: joins.clone(),
        subquery_joins: subquery_joins.clone(),
        order_by: order_by.clone(),
        limit: *limit,
        offset: *offset,
        projection: projection.clone(),
        distinct: distinct.clone(),
        computed: computed.clone(),
        index_hint: *index_hint,
        ..SelectQuery::new(model)
    };
    // An INTERSECT after a UNION / EXCEPT since the last wrap closes one.
    let mut mixed = false;
    let wraps: Vec<bool> = query
        .compound
        .iter()
        .map(|branch| {
            let intersect = branch.op == SetOp::Intersection;
            let wrap = intersect && mixed;
            mixed = (mixed && !wrap) || !intersect;
            wrap
        })
        .collect();
    for _ in wraps.iter().filter(|w| **w) {
        write_select_from_derived(b, &head);
    }
    let head_scoped = !head.order_by.is_empty() || head.limit.is_some() || head.offset.is_some();
    // The head names the merged columns.
    b.label_model_cols = true;
    if head_scoped {
        write_select_from_derived(b, &head);
        write_select_inner(b, &head, false)?;
        b.sql.push(')');
        b.sql.push_str(" AS ");
        b.write_ident("__rustango_b0");
    } else {
        write_select_inner(b, &head, false)?;
    }

    for (i, branch) in query.compound.iter().enumerate() {
        if wraps[i] {
            b.sql.push_str(") AS ");
            b.write_ident(&format!("__rustango_l{i}"));
        }
        b.sql.push(' ');
        b.sql.push_str(branch.op.keyword());
        b.sql.push(' ');
        // A branch is the head's sibling: its frame replaces the head's,
        // so its own `OuterRef` reaches the enclosing query.
        let head_frame = b.scope_stack.pop();
        let frame = b.correlated_scope(branch.query.model);
        b.scope_stack.push(frame);
        // Plain branches emit inline; `SELECT … UNION SELECT …` is
        // valid everywhere and needs no alias.
        let scoped = !branch.query.order_by.is_empty()
            || branch.query.limit.is_some()
            || branch.query.offset.is_some();
        let r = if branch.query.compound.is_empty() {
            if scoped {
                write_select_from_derived(b, &branch.query);
                let r = write_select_inner(b, &branch.query, false);
                b.sql.push(')');
                if r.is_ok() {
                    b.sql.push_str(" AS ");
                    b.write_ident(&format!("__rustango_b{}", i + 1));
                }
                r
            } else {
                write_select_inner(b, &branch.query, false)
            }
        } else {
            // Nested compound: recurse, wrapped the same way.
            write_select_from_derived(b, &branch.query);
            let r = write_compound_select(b, &branch.query);
            b.sql.push(')');
            if r.is_ok() {
                b.sql.push_str(" AS ");
                b.write_ident(&format!("__rustango_b{}", i + 1));
            }
            r
        };
        b.scope_stack.pop();
        b.scope_stack.extend(head_frame);
        r?;
    }

    // Clauses for the merged result. No qualifier: the "table" here
    // is the merged rows, not a join target.
    write_order_limit_offset(
        b,
        &query.compound_order_by,
        query.compound_limit,
        query.compound_offset,
    )?;

    if let Some(lock) = &query.lock_mode {
        write_lock_clause(b, lock);
    }

    Ok(())
}

/// `SELECT <columns> FROM (`, over a derived table holding `query`. MySQL
/// counts a `*` as one column inside `EXISTS` (error 1222), so there the
/// columns are named, unless one has no name or two share one.
fn write_select_from_derived(b: &mut Sql<'_>, query: &SelectQuery) {
    b.sql.push_str("SELECT ");
    let labels = match b.d.kind() {
        DialectKind::Mysql if query.computed.is_empty() => result_labels(query),
        _ => Vec::new(),
    };
    let distinct = labels.iter().collect::<HashSet<_>>().len() == labels.len();
    if distinct && !labels.is_empty() {
        write_labels(b, &labels);
    } else {
        b.sql.push('*');
    }
    b.sql.push_str(" FROM (");
}

/// The names of `query`'s result columns; a computed value has none.
fn result_labels(query: &SelectQuery) -> Vec<String> {
    let own = match &query.projection {
        Some(cols) => cols.clone(),
        None => query.model.scalar_fields().map(|f| f.column).collect(),
    };
    own.into_iter()
        .map(|col| match col.split_once('.') {
            Some((alias, c)) => joins::joined_label(alias, c).to_string(),
            None => col.to_owned(),
        })
        .chain(query.joins.iter().flat_map(|j| {
            j.project
                .iter()
                .map(|c| joins::joined_label(j.alias, c).to_string())
        }))
        .collect()
}

fn write_labels(b: &mut Sql<'_>, labels: &[String]) {
    for (i, label) in labels.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        b.write_ident(label);
    }
}

/// Model columns the merged ORDER BY names but the projection leaves out.
fn order_cols_outside_projection(query: &SelectQuery) -> Vec<&'static str> {
    let Some(projection) = &query.projection else {
        return Vec::new();
    };
    let mut extra = Vec::new();
    for item in &query.compound_order_by {
        if let OrderItem::Column { column, .. } = item {
            if !projection.contains(column)
                && !extra.contains(column)
                && query.model.field_by_column(column).is_some()
            {
                extra.push(*column);
            }
        }
    }
    extra
}

/// A set operation ordered by `extra` columns its projection drops: every
/// branch also selects them, and an outer SELECT keeps the projected ones
/// (plus `__rustango_total` when `with_total`). Only for UNION ALL without
/// DISTINCT: a wider row would change what counts as a duplicate.
fn write_compound_ordered_outside(
    b: &mut Sql<'_>,
    query: &SelectQuery,
    extra: &[&'static str],
    with_total: bool,
) -> Result<(), SqlError> {
    fn dedupes(q: &SelectQuery) -> bool {
        matches!(q.distinct, Some(DistinctMode::All))
            || q.compound
                .iter()
                .any(|branch| branch.op != SetOp::UnionAll || dedupes(&branch.query))
    }
    if dedupes(query) {
        return Err(SqlError::SetOpOrderOutsideProjection { column: extra[0] });
    }
    fn widen(q: &mut SelectQuery, extra: &[&'static str]) {
        if let Some(projection) = &mut q.projection {
            for col in extra {
                if !projection.contains(col) {
                    projection.push(col);
                }
            }
        }
        for branch in &mut q.compound {
            widen(&mut branch.query, extra);
        }
    }
    let mut merged = SelectQuery {
        compound_order_by: Vec::new(),
        compound_limit: None,
        compound_offset: None,
        lock_mode: None,
        ..query.clone()
    };
    widen(&mut merged, extra);
    b.sql.push_str("SELECT ");
    write_labels(b, &result_labels(query));
    if with_total {
        b.sql.push_str(", COUNT(*) OVER () AS ");
        b.write_ident("__rustango_total");
    }
    b.sql.push_str(" FROM (");
    write_compound_select(b, &merged)?;
    b.sql.push_str(") AS ");
    b.write_ident("__rustango_set");
    write_order_limit_offset(
        b,
        &query.compound_order_by,
        query.compound_limit,
        query.compound_offset,
    )?;
    // The paginated form drops the lock, as `write_compound_with_total` does.
    if let Some(lock) = query.lock_mode.as_ref().filter(|_| !with_total) {
        write_lock_clause(b, lock);
    }
    Ok(())
}

/// Write a projected `alias.col` as `"alias"."col" AS "alias__col"`, like a
/// join's own columns; `false` for a bare model column.
fn write_joined_projection(b: &mut Sql<'_>, col: &str) -> bool {
    let Some((alias, c)) = col.split_once('.') else {
        return false;
    };
    b.write_alias(alias);
    b.sql.push('.');
    b.write_ident(c);
    b.sql.push_str(" AS ");
    b.write_joined_label(alias, c);
    true
}

/// Portable stand-in for PG's `SELECT DISTINCT ON (cols)` on MySQL
/// and SQLite. It ranks rows per partition with `ROW_NUMBER()` and
/// keeps the first of each. The caller's `ORDER BY` decides both
/// which row wins and the final row order.
///
/// Layout:
/// ```text
/// SELECT <orig_cols>, <join_cols> FROM (
///   SELECT <orig_cols>, <join_cols>, <order> AS __rustango_order<i>,
///          ROW_NUMBER() OVER (PARTITION BY <cols> ORDER BY <order>) AS __rn
///   FROM <table> [JOIN ...] WHERE <where>
/// ) sub
/// WHERE __rn = 1
/// [ORDER BY __rustango_order<i>] [LIMIT N] [OFFSET M]
/// ```
fn write_distinct_on_via_window(
    b: &mut Sql<'_>,
    query: &SelectQuery,
    distinct_cols: &[&'static str],
) -> Result<(), SqlError> {
    // The inner SELECT does the joins, so it qualifies the model's own
    // columns to avoid a name clash with a joined one. The derived
    // table `sub` then exposes them under their bare names.
    let qualify = !query.joins.is_empty() || !query.subquery_joins.is_empty();
    let scope = b.scope_or(query.model);

    // Outer SELECT: projection columns only, no __rn.
    b.sql.push_str("SELECT ");
    let mut first_col = true;
    if let Some(cols) = query.projection.as_ref() {
        for col in cols {
            if !first_col {
                b.sql.push_str(", ");
            }
            first_col = false;
            match col.split_once('.') {
                Some((alias, c)) => b.write_joined_label(alias, c),
                None => b.write_ident(col),
            }
        }
    } else {
        for field in query.model.scalar_fields() {
            if !first_col {
                b.sql.push_str(", ");
            }
            first_col = false;
            b.write_ident(field.column);
        }
    }
    for join in &query.joins {
        for col in &join.project {
            b.sql.push_str(", ");
            b.write_joined_label(join.alias, col);
        }
    }
    for i in 0..query.computed.len() {
        if !mem::take(&mut first_col) {
            b.sql.push_str(", ");
        }
        b.write_ident(&distinct_on_value_label(i));
    }
    // Counted over the survivors, which `sub` exposes.
    if let Some(child) = b.child_count.take() {
        write_child_count(b, "sub", child)?;
    }
    b.sql.push_str(" FROM (");

    // Inner SELECT: the same projection plus __rn.
    b.sql.push_str("SELECT");
    write_index_hint(b, query, scope.name);
    b.sql.push(' ');
    let mut inner_first = true;
    if let Some(cols) = query.projection.as_ref() {
        for col in cols {
            if !inner_first {
                b.sql.push_str(", ");
            }
            inner_first = false;
            if !write_joined_projection(b, col) {
                write_model_col(b, scope.name, col, qualify, false);
            }
        }
    } else {
        for field in query.model.scalar_fields() {
            if !inner_first {
                b.sql.push_str(", ");
            }
            inner_first = false;
            write_model_col(b, scope.name, field.column, qualify, false);
        }
    }
    for join in &query.joins {
        for col in &join.project {
            b.sql.push_str(", ");
            b.write_alias(join.alias);
            b.sql.push('.');
            b.write_ident(col);
            b.sql.push_str(" AS ");
            b.write_joined_label(join.alias, col);
        }
    }
    for (i, value) in query.computed.iter().enumerate() {
        if !mem::take(&mut inner_first) {
            b.sql.push_str(", ");
        }
        write_expr(b, value, None)?;
        b.sql.push_str(" AS ");
        b.write_ident(&distinct_on_value_label(i));
    }
    // Each sort key, so the outer ORDER BY can read relation and unprojected ones.
    for (i, item) in query.order_by.iter().enumerate() {
        if !matches!(item, OrderItem::Random) {
            b.sql.push_str(", ");
            write_order_target(b, item)?;
            b.sql.push_str(" AS ");
            b.write_ident(&distinct_on_order_label(i));
        }
    }
    // ROW_NUMBER() OVER (PARTITION BY ... ORDER BY ...) AS __rn
    b.sql.push_str(", ROW_NUMBER() OVER (PARTITION BY ");
    for (i, col) in distinct_cols.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        write_model_col(b, scope.name, col, qualify, false);
    }
    // The outer ORDER BY's writer, so the ranking keeps its NULLS order.
    write_order_limit_offset_with(b, &query.order_by, None, None, |b, _, item| {
        if let OrderItem::Column { column, .. } = item {
            write_model_col(b, scope.name, column, qualify, false);
            Ok(())
        } else {
            write_order_target(b, item)
        }
    })?;
    b.sql.push_str(") AS __rn FROM ");
    scope.write_from(b);
    // The joins sit in the inner SELECT next to the ROW_NUMBER()
    // partition, so they shape the rows the window ranks.
    write_model_joins(b, &query.joins)?;
    write_subquery_joins(b, &query.subquery_joins)?;
    write_where_with_search(
        b,
        &query.where_clause,
        query.search.as_ref(),
        Some(query.model),
    )?;

    // Locks every row the window ranks, not only the survivors: the outer
    // SELECT reads a derived table and would lock nothing.
    if let Some(lock) = &query.lock_mode {
        write_lock_clause(b, lock);
    }
    b.sql.push_str(") sub WHERE sub.__rn = 1");

    // Outer ORDER BY / LIMIT / OFFSET — applied to the survivors, by the
    // sort keys `sub` exposes.
    b.with_qualifier(None, |b| {
        write_order_limit_offset_with(
            b,
            &query.order_by,
            query.limit,
            query.offset,
            |b, i, item| {
                if matches!(item, OrderItem::Random) {
                    return write_order_target(b, item);
                }
                b.write_ident(&distinct_on_order_label(i));
                Ok(())
            },
        )
    })?;

    Ok(())
}

fn distinct_on_order_label(i: usize) -> String {
    format!("__rustango_order{i}")
}

fn distinct_on_value_label(i: usize) -> String {
    format!("__rustango_value{i}")
}

/// Derived-table joins: `JOIN [LATERAL] (<subquery>) AS alias ON …`.
/// They project no columns; they only filter or correlate.
fn write_subquery_joins(b: &mut Sql<'_>, subquery_joins: &[SubqueryJoin]) -> Result<(), SqlError> {
    for sj in subquery_joins {
        let kind_kw = match sj.kind {
            JoinKind::Inner => "INNER JOIN",
            JoinKind::Left => "LEFT JOIN",
            // The builders only produce Inner / Left here.
            JoinKind::Right => {
                return Err(SqlError::JoinKindNotSupported {
                    kind: "RIGHT (subquery)",
                    dialect: b.d.name(),
                });
            }
            JoinKind::Full => {
                return Err(SqlError::JoinKindNotSupported {
                    kind: "FULL (subquery)",
                    dialect: b.d.name(),
                });
            }
        };
        b.sql.push(' ');
        b.sql.push_str(kind_kw);
        if sj.lateral {
            // PG + MySQL ≥ 8.0.14 only; SQLite has no LATERAL.
            if b.d.kind() == DialectKind::Sqlite {
                return Err(SqlError::LateralJoinNotSupported {
                    dialect: b.d.name(),
                });
            }
            if b.d.kind() == DialectKind::Mysql {
                // MariaDB has no LATERAL: its syntax error names the reason.
                b.sql.push(' ');
                ByServer {
                    mysql: "LATERAL",
                    mariadb: "~ LATERAL_JOIN_IS_NOT_SUPPORTED_ON_MARIADB",
                }
                .write(&mut b.sql);
            } else {
                b.sql.push_str(" LATERAL");
            }
        }
        b.sql.push_str(" (");
        // The subquery writers push their own scope frame, so an
        // `OuterRef` inside a LATERAL subquery resolves to the
        // enclosing query.
        // Only a LATERAL subquery can see the query it joins.
        match (&sj.subquery, sj.lateral) {
            (DerivedSource::Select(s), true) => write_select(b, s)?,
            (DerivedSource::Select(s), false) => write_derived_select(b, s)?,
            (DerivedSource::Aggregate(a), true) => write_aggregate(b, a)?,
            (DerivedSource::Aggregate(a), false) => {
                write_aggregate_as(b, a, Scope::plain(a.model))?;
            }
        }
        b.sql.push_str(") AS ");
        b.write_alias(sj.alias);
        // An empty `on` gives `ON true`, the LATERAL shape where the
        // correlation lives in the subquery's WHERE. Otherwise the
        // caller's predicate, with bare columns bound to the alias.
        if sj.on.is_empty() {
            b.sql.push_str(" ON true");
        } else {
            b.sql.push_str(" ON ");
            let alias = sj.alias;
            b.with_qualifier(Some(Qualifier::Join(alias)), |b| {
                write_where_expr(b, &sj.on, None)
            })?;
        }
    }
    Ok(())
}

/// `order_helpers`: a lone top-level SELECT, not a subquery or set-operation
/// branch, so it may add DISTINCT's ORDER BY helper columns.
fn write_select_inner(
    b: &mut Sql<'_>,
    query: &SelectQuery,
    order_helpers: bool,
) -> Result<(), SqlError> {
    with_joins(b, &query.joins, &query.subquery_joins, |b| {
        write_select_body(b, query, order_helpers)
    })
}

/// Run `f` with the current query's joins open; see [`Sql::open_join`].
fn with_joins<'j>(
    b: &mut Sql<'_>,
    joins: impl IntoIterator<Item = &'j crate::core::Join>,
    derived: &[SubqueryJoin],
    f: impl FnOnce(&mut Sql<'_>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let mark = b.joined.len();
    for j in joins {
        b.open_join(j.alias, Some(j.target));
    }
    for j in derived {
        b.open_join(j.alias, None);
    }
    let r = f(b);
    b.joined.truncate(mark);
    r
}

fn write_select_body(
    b: &mut Sql<'_>,
    query: &SelectQuery,
    order_helpers: bool,
) -> Result<(), SqlError> {
    let qualify = !query.joins.is_empty() || !query.subquery_joins.is_empty();
    let q = qualify.then_some(Qualifier::Base(b.scope_or(query.model).name));
    b.with_qualifier(q, |b| {
        write_select_body_qualified(b, query, qualify, order_helpers)
    })
}

fn write_select_body_qualified(
    b: &mut Sql<'_>,
    query: &SelectQuery,
    qualify: bool,
    order_helpers: bool,
) -> Result<(), SqlError> {
    let label = mem::take(&mut b.label_model_cols) && qualify;
    // `.distinct_on(cols)` is native on PG. Elsewhere the window
    // fallback emits the whole statement, so return early.
    if let Some(DistinctMode::On(cols)) = &query.distinct {
        if b.d.kind() != DialectKind::Postgres {
            return write_distinct_on_via_window(b, query, cols);
        }
    }

    let scope = b.scope_or(query.model);
    // Only a SELECT that opens the statement sets its result columns.
    let opens_statement = b.sql.is_empty();
    b.sql.push_str("SELECT");
    write_index_hint(b, query, scope.name);
    b.sql.push(' ');
    // Plain `DISTINCT` works on every dialect; `DISTINCT ON` is PG
    // only, and the other dialects already returned above.
    if let Some(distinct) = &query.distinct {
        match distinct {
            DistinctMode::All => b.sql.push_str("DISTINCT "),
            DistinctMode::On(cols) => {
                b.sql.push_str("DISTINCT ON (");
                for (i, col) in cols.iter().enumerate() {
                    if i > 0 {
                        b.sql.push_str(", ");
                    }
                    write_model_col(b, scope.name, col, qualify, false);
                }
                b.sql.push_str(") ");
            }
        }
    }
    let mut first_col = true;
    if let Some(cols) = query.projection.as_ref() {
        // A `.values()`-style projection: emit exactly these columns,
        // in this order. The builder already checked they resolve.
        for col in cols {
            if !first_col {
                b.sql.push_str(", ");
            }
            first_col = false;
            if write_joined_projection(b, col) {
                continue;
            }
            write_model_col(b, scope.name, col, qualify, label);
        }
    } else {
        for field in query.model.scalar_fields() {
            if !first_col {
                b.sql.push_str(", ");
            }
            first_col = false;
            write_model_col(b, scope.name, field.column, qualify, label);
        }
        if opens_statement {
            b.leading = Some(query.model);
        }
    }
    for join in &query.joins {
        for col in &join.project {
            if !mem::take(&mut first_col) {
                b.sql.push_str(", ");
            }
            b.write_alias(join.alias);
            b.sql.push('.');
            b.write_ident(col);
            b.sql.push_str(" AS ");
            b.write_joined_label(join.alias, col);
        }
    }
    let aggregates = mem::replace(&mut b.aggregate_allowed, true);
    let computed = query.computed.iter().try_for_each(|value| {
        if !mem::take(&mut first_col) {
            b.sql.push_str(", ");
        }
        write_expr(b, value, None)
    });
    b.aggregate_allowed = aggregates;
    computed?;
    if first_col {
        b.sql.push('1');
    }
    let needs_helpers = query.distinct.is_some() && distinct_order_helpers(query).next().is_some();
    if order_helpers && needs_helpers {
        write_distinct_order_helpers(b, query)?;
    }
    // Written before FROM, so the WHERE binds appear twice, in text order.
    if let Some(count) = b.total.take() {
        b.sql.push_str(", (");
        write_count(b, &count)?;
        b.sql.push_str(") AS ");
        b.write_ident("__rustango_total");
    }
    if let Some(child) = b.child_count.take() {
        write_child_count(b, scope.name, child)?;
    }

    b.sql.push_str(" FROM ");
    scope.write_from(b);

    write_model_joins(b, &query.joins)?;

    write_subquery_joins(b, &query.subquery_joins)?;

    write_where_with_search(
        b,
        &query.where_clause,
        query.search.as_ref(),
        Some(query.model),
    )?;

    // A nested DISTINCT can't carry the helpers; with no LIMIT/OFFSET its
    // ORDER BY changes nothing, so drop it rather than fail on PG/MySQL.
    // A DISTINCT ON keeps its own: it picks the row of each group.
    let drop_order = needs_helpers
        && !order_helpers
        && matches!(query.distinct, Some(DistinctMode::All))
        && query.limit.is_none()
        && query.offset.is_none();
    let order_by: &[OrderItem] = if drop_order { &[] } else { &query.order_by };
    if order_helpers && needs_helpers {
        // PG matches an expression to its helper by text, which differs
        // once it binds a value, so sort by the helper's name.
        write_order_limit_offset_with(b, order_by, query.limit, query.offset, |b, i, item| {
            if helper_expr(item).is_some() {
                b.write_ident(&format!("__rustango_order{i}"));
                Ok(())
            } else {
                write_order_target(b, item)
            }
        })?;
    } else {
        write_order_limit_offset(b, order_by, query.limit, query.offset)?;
    }

    if let Some(lock) = &query.lock_mode {
        write_lock_clause(b, lock);
    }

    Ok(())
}

/// A model column in a select list, `"t"."col"` under joins so it cannot
/// clash with a joined one; `label` adds `AS "col"`.
fn write_model_col(b: &mut Sql<'_>, table: &str, col: &str, qualify: bool, label: bool) {
    if qualify {
        b.write_ident(table);
        b.sql.push('.');
    }
    b.write_ident(col);
    if label {
        b.sql.push_str(" AS ");
        b.write_ident(col);
    }
}

/// PG and MySQL want a DISTINCT query's ORDER BY terms in the select
/// list. Each missing term is added last, so value rows can drop it
/// (see `values_width`).
fn write_distinct_order_helpers(b: &mut Sql<'_>, query: &SelectQuery) -> Result<(), SqlError> {
    for (i, expr) in distinct_order_helpers(query) {
        b.sql.push_str(", ");
        write_expr(b, &expr, None)?;
        b.sql.push_str(" AS ");
        b.write_ident(&format!("__rustango_order{i}"));
    }
    Ok(())
}

/// The ORDER BY terms the select list lacks — a relation column no join
/// projects, or a base column outside a `values()` projection — with
/// their position.
fn distinct_order_helpers(query: &SelectQuery) -> impl Iterator<Item = (usize, Expr)> + '_ {
    query
        .order_by
        .iter()
        .enumerate()
        .filter_map(|(i, item)| match item {
            OrderItem::Expr {
                expr: expr @ Expr::AliasedColumn { alias, column },
                ..
            } => {
                let projected = query
                    .joins
                    .iter()
                    .any(|j| j.alias == *alias && j.project.contains(column));
                (!projected).then(|| (i, expr.clone()))
            }
            OrderItem::Column { column, .. }
            | OrderItem::Expr {
                expr: Expr::Column(column),
                ..
            } => {
                let projected = query
                    .projection
                    .as_ref()
                    .is_none_or(|cols| cols.contains(column));
                (!projected).then_some((i, Expr::Column(column)))
            }
            _ => helper_expr(item).map(|expr| (i, expr.clone())),
        })
}

/// An ORDER BY expression that is not a plain column: under DISTINCT it
/// always gets a helper, and the ORDER BY names that helper.
fn helper_expr(item: &OrderItem) -> Option<&Expr> {
    match item {
        OrderItem::Expr {
            expr: Expr::Column(_) | Expr::AliasedColumn { .. },
            ..
        }
        | OrderItem::Column { .. }
        | OrderItem::Random => None,
        OrderItem::Expr { expr, .. } => Some(expr),
    }
}

/// Emit `FOR [NO KEY] UPDATE | FOR SHARE [OF t1, t2] [SKIP LOCKED | NOWAIT]`
/// for `select_for_update()` and `for_share()`.
///
/// Postgres supports all of it. MySQL 8.0.1+ has everything but
/// `NO KEY`, which falls back to the stricter plain `FOR UPDATE`.
/// SQLite has no row locks at all, so the clause is dropped there;
/// a transaction locks the whole database instead.
///
/// `SKIP LOCKED` wins over `NOWAIT` when both are set. They cannot
/// both appear in one statement. A share lock keeps either one.
fn write_lock_clause(b: &mut Sql<'_>, lock: &crate::core::LockMode) {
    if b.d.kind() == DialectKind::Sqlite {
        // Warn so someone debugging concurrency against a SQLite
        // fixture sees that the clause did nothing. Apps that rely on
        // SQLite's single-writer lock can silence it.
        if !lock.silent_on_sqlite {
            tracing::warn!(
                target: "rustango::sql::lock",
                skip_locked = lock.skip_locked,
                nowait = lock.nowait,
                "{} modifier dropped — SQLite has no row-level lock syntax. \
                 The transaction's implicit global writer lock applies. \
                 Set `LockMode {{ silent_on_sqlite: true, .. }}` (or call \
                 `.silent_on_sqlite()` on the QuerySet) to suppress this warning.",
                if lock.share { "for_share" } else { "select_for_update" }
            );
        }
        return;
    }
    // Both carry their leading space.
    let mut of = String::new();
    for (i, t) in lock.of.iter().enumerate() {
        of.push_str(if i == 0 { " OF " } else { ", " });
        b.d.push_quoted_ident(&mut of, t);
    }
    // One statement takes at most one.
    let wait = if lock.skip_locked {
        " SKIP LOCKED"
    } else if lock.nowait {
        " NOWAIT"
    } else {
        ""
    };
    let mysql = b.d.kind() == DialectKind::Mysql;
    if lock.share && mysql {
        // MariaDB has only the older form; MySQL 8 takes `OF` and a wait
        // only after `FOR SHARE`.
        b.sql.push(' ');
        ByServer {
            mysql: &format!("FOR SHARE{of}{wait}"),
            mariadb: &format!("LOCK IN SHARE MODE{wait}"),
        }
        .write(&mut b.sql);
        return;
    }
    b.sql.push_str(match (lock.share, lock.no_key && !mysql) {
        (true, _) => " FOR SHARE",
        (false, true) => " FOR NO KEY UPDATE",
        (false, false) => " FOR UPDATE",
    });
    if mysql && !of.is_empty() {
        // MariaDB has no `OF`: it locks every table the query reads.
        b.sql.push(' ');
        ByServer {
            mysql: of.trim_start(),
            mariadb: "",
        }
        .write(&mut b.sql);
    } else {
        b.sql.push_str(&of);
    }
    b.sql.push_str(wait);
}

// ---- COUNT ----

pub(super) fn write_count(b: &mut Sql<'_>, query: &CountQuery) -> Result<(), SqlError> {
    let scope = Scope::plain(query.model);
    b.scope_stack.push(scope);
    let r = (|| {
        b.sql.push_str("SELECT COUNT(*)");
        write_from_source(b, scope, query.source.as_deref())?;
        write_where_with_search(
            b,
            &query.where_clause,
            query.search.as_ref(),
            Some(query.model),
        )?;
        Ok(())
    })();
    b.scope_stack.pop();
    r
}

/// ` FROM "<table>"`, or ` FROM (<source>) AS "<table>"` so the outer
/// clauses resolve against the derived rows unchanged.
fn write_from_source(
    b: &mut Sql<'_>,
    scope: Scope,
    source: Option<&SelectQuery>,
) -> Result<(), SqlError> {
    b.sql.push_str(" FROM ");
    if let Some(sub) = source {
        b.sql.push('(');
        // The outer query reads named columns, so DISTINCT's helpers are safe.
        write_select_as(b, sub, Scope::plain(sub.model), true)?;
        b.sql.push_str(") AS ");
        b.write_ident(scope.name);
    } else {
        scope.write_from(b);
    }
    Ok(())
}

// ---- AGGREGATE ----

/// Emit the `KIND JOIN <target> AS <alias> ON <pred>` clauses shared
/// by the SELECT and aggregate writers.
fn write_model_joins(b: &mut Sql<'_>, joins: &[crate::core::Join]) -> Result<(), SqlError> {
    for join in joins {
        // Reject a join kind the dialect lacks before writing
        // anything, so the user gets a clear error instead of a
        // driver parse failure. PG has all four; MySQL has no FULL;
        // SQLite has neither RIGHT nor FULL.
        let kind_kw = match (join.kind, b.d.kind()) {
            (JoinKind::Inner, _) => "INNER JOIN",
            (JoinKind::Left, _) => "LEFT JOIN",
            (JoinKind::Right, DialectKind::Sqlite) => {
                return Err(SqlError::JoinKindNotSupported {
                    kind: "RIGHT",
                    dialect: b.d.name(),
                });
            }
            (JoinKind::Right, DialectKind::Postgres | DialectKind::Mysql) => "RIGHT JOIN",
            (JoinKind::Full, DialectKind::Postgres) => "FULL OUTER JOIN",
            (JoinKind::Full, DialectKind::Mysql | DialectKind::Sqlite) => {
                return Err(SqlError::JoinKindNotSupported {
                    kind: "FULL",
                    dialect: b.d.name(),
                });
            }
        };
        // Empty `on` (e.g. `WhereExpr::And(vec![])`) is the legitimate
        // "no WHERE filter" marker at the top of a SELECT/UPDATE, but
        // inside an ON it would emit `ON ` with a literal hole — a
        // parse error on every backend. Mirror of `EmptyCaseWhenCondition`.
        if join.on.is_empty() {
            return Err(SqlError::EmptyJoinOnCondition);
        }
        b.sql.push(' ');
        b.sql.push_str(kind_kw);
        b.sql.push(' ');
        let name = b.alias_ref(join.alias);
        b.write_model_table(join.target, Some(&name));
        b.sql.push_str(" ON ");
        // Bare columns in the ON predicate resolve to the joined
        // alias here. Use `Expr::AliasedColumn` to point elsewhere.
        b.with_qualifier(Some(Qualifier::Join(join.alias)), |b| {
            write_where_expr(b, &join.on, Some(join.target))
        })?;
    }
    Ok(())
}

/// An aggregate that may correlate to the enclosing query through `OuterRef`.
pub(super) fn write_aggregate(b: &mut Sql<'_>, query: &AggregateQuery) -> Result<(), SqlError> {
    let scope = b.correlated_scope(query.model);
    write_aggregate_as(b, query, scope)
}

fn write_aggregate_as(
    b: &mut Sql<'_>,
    query: &AggregateQuery,
    scope: Scope,
) -> Result<(), SqlError> {
    // The scope frame gives a HAVING predicate's aggregates a model
    // to resolve their COALESCE-default cast against.
    b.scope_stack.push(scope);
    // A derived source's joins too: its rows keep their columns.
    let source = query.source.iter().flat_map(|s| &s.joins);
    let r = with_joins(b, query.joins.iter().chain(source), &[], |b| {
        write_aggregate_inner(b, query, scope)
    });
    b.scope_stack.pop();
    r
}

/// Emit one group-by or projection column for the aggregate writer.
/// A dotted `alias.col` becomes `"alias"."col"`. A bare `col` is
/// qualified with the model table when there are joins, to keep it
/// apart from a joined column, and left bare otherwise. With
/// `project`, it also gets a stable `AS` label — `alias__col` for a
/// dotted ref, the bare name otherwise — so dict-row keys are
/// predictable.
fn write_agg_group_col(
    b: &mut Sql<'_>,
    col: &str,
    scope: Scope,
    has_joins: bool,
    derived: bool,
    project: bool,
) {
    let model_table = scope.name;
    if let Some((alias, c)) = col.split_once('.') {
        let flat = joins::joined_label(alias, c);
        // A derived source already projects the joined column as `alias__col`.
        if derived && alias != scope.model.table {
            b.write_ident(model_table);
            b.sql.push('.');
            b.write_ident(&flat);
        } else {
            let alias = b.alias_ref(alias).into_owned();
            b.write_ident(&alias);
            b.sql.push('.');
            b.write_ident(c);
        }
        if project {
            b.sql.push_str(" AS ");
            b.write_ident(&flat);
        }
    } else if has_joins {
        b.write_ident(model_table);
        b.sql.push('.');
        b.write_ident(col);
        if project {
            b.sql.push_str(" AS ");
            b.write_ident(col);
        }
    } else {
        b.write_ident(col);
    }
}

fn write_aggregate_inner(
    b: &mut Sql<'_>,
    query: &AggregateQuery,
    scope: Scope,
) -> Result<(), SqlError> {
    b.sql.push_str("SELECT ");
    let has_joins = !query.joins.is_empty();
    let derived = query.source.is_some();
    // Outside the derived table its joins are plain columns.
    let hidden = query.source.as_deref().map(|src| DerivedJoins {
        depth: b.scope_stack.len(),
        table: scope.name,
        aliases: src.joins.iter().map(|j| j.alias).collect(),
    });
    let prev_derived = mem::replace(&mut b.derived_joins, hidden);
    let r = write_aggregate_body(b, query, scope, has_joins, derived);
    b.derived_joins = prev_derived;
    r
}

fn write_aggregate_body(
    b: &mut Sql<'_>,
    query: &AggregateQuery,
    scope: Scope,
    has_joins: bool,
    derived: bool,
) -> Result<(), SqlError> {
    let mut items = 0;
    let mut keys = GroupKeys {
        depth: b.scope_stack.len(),
        keys: Vec::new(),
    };
    let mut comma = |b: &mut Sql<'_>| {
        if items > 0 {
            b.sql.push_str(", ");
        }
        items += 1;
        items
    };

    for col in &query.group_by {
        comma(b);
        write_agg_group_col(b, col, scope, has_joins, derived, /*project=*/ true);
    }
    // A joined table may share a column name, so base columns name their table.
    let q = has_joins.then_some(Qualifier::Base(scope.name));
    b.with_qualifier(q, |b| {
        for g in &query.group_by_exprs {
            let Some(alias) = &g.alias else { continue };
            let position = comma(b);
            let start = b.sql.len();
            write_number_arg(b, &g.expr)?;
            // PostgreSQL knows no alias in HAVING; the same `$n` keeps it the same key.
            let text = match b.d.kind() {
                DialectKind::Postgres => b.sql[start..].to_owned(),
                _ => b.d.quote_ident(alias),
            };
            keys.keys.push((g.expr.clone(), text, position));
            b.sql.push_str(" AS ");
            b.write_ident(alias);
        }
        // A value here may be made of totals, such as a rounded sum.
        let prev = mem::replace(&mut b.aggregate_allowed, true);
        for (alias, expr) in &query.aggregates {
            comma(b);
            write_aggregate_expr(b, expr, query.model)?;
            b.sql.push_str(" AS ");
            b.write_ident(alias.as_ref());
        }
        b.aggregate_allowed = prev;
        Ok::<_, SqlError>(())
    })?;

    write_from_source(b, scope, query.source.as_deref())?;
    write_model_joins(b, &query.joins)?;
    b.with_qualifier(q, |b| {
        write_where(b, &query.where_clause, Some(query.model))
    })?;

    if !query.group_by.is_empty() || !query.group_by_exprs.is_empty() {
        b.sql.push_str(" GROUP BY ");
        for (i, col) in query.group_by.iter().enumerate() {
            if i > 0 {
                b.sql.push_str(", ");
            }
            write_agg_group_col(b, col, scope, has_joins, derived, /*project=*/ false);
        }
        b.with_qualifier(q, |b| {
            let mut named = keys.keys.iter();
            for (i, g) in query.group_by_exprs.iter().enumerate() {
                if i > 0 || !query.group_by.is_empty() {
                    b.sql.push_str(", ");
                }
                match g.alias.as_ref().and_then(|_| named.next()) {
                    // By position: a repeated bind would be another value to the server.
                    Some((_, _, position)) => {
                        let _ = write!(b.sql, "{position}");
                    }
                    None => write_expr(b, &g.expr, None)?,
                }
            }
            Ok::<_, SqlError>(())
        })?;
    }

    let prev = b.group_keys.replace(keys);
    let r = b.with_qualifier(q, |b| write_aggregate_tail(b, query));
    b.group_keys = prev;
    r
}

/// The HAVING, ORDER BY and LIMIT of a grouped aggregate.
fn write_aggregate_tail(b: &mut Sql<'_>, query: &AggregateQuery) -> Result<(), SqlError> {
    if let Some(having) = &query.having {
        b.sql.push_str(" HAVING ");
        // Aggregates are legal in HAVING. Restore afterwards so
        // nested subqueries do not inherit the permission.
        let prev = b.aggregate_allowed;
        b.aggregate_allowed = true;
        let r = write_where_expr(b, having, Some(query.model));
        b.aggregate_allowed = prev;
        r?;
    }

    // An aggregating query may `ORDER BY COUNT(*) DESC`; a plain
    // SELECT may not.
    let prev = b.aggregate_allowed;
    b.aggregate_allowed = true;
    let r = write_order_limit_offset(b, &query.order_by, query.limit, query.offset);
    b.aggregate_allowed = prev;
    r
}

/// The cast an aggregate needs so the decoder can read it. Databases
/// widen `SUM` and `AVG` to NUMERIC or DECIMAL; the writer casts them
/// back to `i64` or `f64`, except a decimal column's `SUM`, which stays exact.
#[derive(Debug, Clone, Copy)]
enum AggCast {
    Int,
    Float,
}

/// The cast an aggregate needs, or `None` when the decoder already handles its
/// type. Count, Max and Min return i64 everywhere; `SUM` follows its argument.
fn aggregate_cast_kind(b: &Sql<'_>, func: AggFunc, arg: Option<&Expr>) -> Option<AggCast> {
    match func {
        AggFunc::Sum => sum_cast(arg.and_then(|a| expr_type(b, a))),
        AggFunc::Avg
        | AggFunc::StdDev
        | AggFunc::StdDevPop
        | AggFunc::Variance
        | AggFunc::VariancePop => Some(AggCast::Float),
        AggFunc::Count | AggFunc::Max | AggFunc::Min | AggFunc::AnyValue => None,
    }
}

/// The cast a `SUM` over a column of type `ty` needs. Only a known integer
/// becomes one: an unknown column may hold fractions, which that would round.
fn sum_cast(ty: Option<FieldType>) -> Option<AggCast> {
    match ty {
        Some(FieldType::F32 | FieldType::F64) => Some(AggCast::Float),
        Some(FieldType::I16 | FieldType::I32 | FieldType::I64 | FieldType::Bool) => {
            Some(AggCast::Int)
        }
        // Exact NUMERIC / DECIMAL, which the decoders read as-is.
        _ => None,
    }
}

/// Wrap an already-written aggregate call in the dialect's cast:
/// `<expr>::bigint` on PG, `(ROUND(…) DIV 1)` on MySQL, and
/// `CAST(… AS INTEGER)` on SQLite, or the float equivalents.
fn apply_agg_cast(d: &dyn Dialect, kind: AggCast, inner: &str) -> String {
    match kind {
        AggCast::Int => d.cast_aggregate_to_int(inner),
        AggCast::Float => d.cast_aggregate_to_float(inner),
    }
}

/// Render an aggregate's inner `ORDER BY`, e.g. `" ORDER BY "name"
/// DESC"`, or `""` when there is none. Every dialect spells it the
/// same way; only its position in the call differs.
fn render_agg_order_by(b: &Sql<'_>, order_by: &[crate::core::OrderClause]) -> String {
    if order_by.is_empty() {
        return String::new();
    }
    let mut s = String::from(" ORDER BY ");
    for (i, o) in order_by.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        push_qualified_col(b, &mut s, o.column);
        if o.desc {
            s.push_str(" DESC");
        }
    }
    s
}

/// What an `AnyValue` call aggregates over.
#[derive(Clone, Copy)]
enum AnyValueArg {
    /// A plain column.
    Column,
    /// The `CASE WHEN <filter> THEN col END` stand-in for `FILTER`,
    /// which yields NULL for every rejected row.
    FilterCase,
}

/// The one writer for `AnyValue`. PG 16+ and MySQL have `any_value()`;
/// SQLite and MariaDB use `min()`, as any value satisfies the contract.
/// Over a filter CASE every dialect uses `MIN`, which skips the NULLs
/// that `ANY_VALUE` may return.
fn any_value_call(b: &Sql<'_>, arg: &str, kind: AnyValueArg) -> String {
    if let AnyValueArg::FilterCase = kind {
        return format!("MIN({arg})");
    }
    match b.d.kind() {
        DialectKind::Mysql => {
            let mut sql = String::new();
            ByServer {
                mysql: &format!("ANY_VALUE({arg})"),
                mariadb: &format!("MIN({arg})"),
            }
            .write(&mut sql);
            sql
        }
        DialectKind::Sqlite => format!("min({arg})"),
        DialectKind::Postgres => format!("any_value({arg})"),
    }
}

/// `<func>([DISTINCT ]<arg>)`, or `COUNT(*)` with no `arg`, cast for the
/// decoder. `filter` keeps only the rows that match. The argument and the filter
/// are written in place, so their binds keep the order of the text.
fn write_total(
    b: &mut Sql<'_>,
    func: AggFunc,
    distinct: bool,
    arg: Option<&Expr>,
    filter: Option<(&WhereExpr, &'static ModelSchema)>,
) -> Result<(), SqlError> {
    let name = match func {
        AggFunc::Count => "COUNT",
        AggFunc::Sum => "SUM",
        AggFunc::Avg => "AVG",
        AggFunc::Max => "MAX",
        AggFunc::Min => "MIN",
        // Spelled by `any_value_call`.
        AggFunc::AnyValue => "",
        AggFunc::StdDev => "STDDEV_SAMP",
        AggFunc::StdDevPop => "STDDEV_POP",
        AggFunc::Variance => "VAR_SAMP",
        AggFunc::VariancePop => "VAR_POP",
    };
    let spread = matches!(
        func,
        AggFunc::StdDev | AggFunc::StdDevPop | AggFunc::Variance | AggFunc::VariancePop
    );
    if spread && b.d.kind() == DialectKind::Sqlite {
        return Err(SqlError::AggregateNotSupportedInDialect {
            aggregate: name,
            dialect: b.d.name(),
        });
    }
    let start = b.sql.len();
    // MySQL has no FILTER keyword: a rejected row gives the total a NULL.
    let case = filter.filter(|_| b.d.kind() == DialectKind::Mysql);
    if let Some((filter, _)) = case {
        b.sql.push_str("CASE WHEN ");
        write_where_expr(b, filter, None)?;
        b.sql.push_str(" THEN ");
    }
    match arg {
        Some(arg) => write_total_arg(b, func, arg)?,
        None => b.sql.push(if case.is_some() { '1' } else { '*' }),
    }
    if case.is_some() {
        b.sql.push_str(" END");
    }
    let inner = b.sql.split_off(start);
    let call = match func {
        AggFunc::AnyValue if case.is_some() => any_value_call(b, &inner, AnyValueArg::FilterCase),
        AggFunc::AnyValue => any_value_call(b, &inner, AnyValueArg::Column),
        _ => format!("{name}({}{inner})", if distinct { "DISTINCT " } else { "" }),
    };
    b.sql.push_str(&call);
    // The cast goes around the whole `(<call> FILTER (…))`: on PG,
    // `SUM(x)::bigint FILTER (…)` is a parse error.
    let native = filter.filter(|_| case.is_none());
    if let Some((filter, model)) = native {
        b.sql.push_str(" FILTER (WHERE ");
        write_where_expr(b, filter, Some(model))?;
        b.sql.push(')');
    }
    if let Some(kind) = aggregate_cast_kind(b, func, arg) {
        let written = b.sql.split_off(start);
        let written = match native {
            Some(_) => format!("({written})"),
            None => written,
        };
        b.sql.push_str(&apply_agg_cast(b.d, kind, &written));
    }
    Ok(())
}

/// The argument of a total. An aggregate or a group key's alias means nothing
/// inside one, also in HAVING.
fn write_total_arg(b: &mut Sql<'_>, func: AggFunc, arg: &Expr) -> Result<(), SqlError> {
    let allowed = mem::replace(&mut b.aggregate_allowed, false);
    let keys = b.group_keys.take();
    let r = match func {
        AggFunc::Count => write_expr(b, arg, None),
        _ => write_number_arg(b, arg),
    };
    b.group_keys = keys;
    b.aggregate_allowed = allowed;
    r
}

/// Write a total's argument or a group key. Integer arithmetic is 64 bits wide
/// on every backend and fails past that; a sum that would lose digits is refused.
fn write_number_arg(b: &mut Sql<'_>, expr: &Expr) -> Result<(), SqlError> {
    if matches!(expr, Expr::Column(_) | Expr::AliasedColumn { .. }) {
        return write_expr(b, expr, None);
    }
    check_arithmetic(b, expr)?;
    let int = expr_type(b, expr).is_some_and(is_int) && has_arithmetic(expr);
    match b.d.kind() {
        DialectKind::Postgres => {
            let wide = widen_ints(b, expr);
            write_expr(b, &wide, None)
        }
        // SQLite turns an overflow into a float: `abs` of the smallest integer
        // is its own "integer overflow" error.
        DialectKind::Sqlite if int => {
            b.sql.push_str("CASE typeof(");
            write_expr(b, expr, None)?;
            b.sql
                .push_str(") WHEN 'real' THEN abs(-9223372036854775807 - 1) ELSE ");
            write_expr(b, expr, None)?;
            b.sql.push_str(" END");
            Ok(())
        }
        DialectKind::Mysql => {
            let outer = mem::replace(&mut b.in_number, true);
            let r = write_expr(b, expr, None);
            b.in_number = outer;
            r
        }
        DialectKind::Sqlite => write_expr(b, expr, None),
    }
}

fn is_int(ty: FieldType) -> bool {
    use crate::core::FieldType as T;
    matches!(ty, T::I16 | T::I32 | T::I64)
}

fn is_fraction(ty: FieldType) -> bool {
    use crate::core::FieldType as T;
    matches!(ty, T::Decimal | T::F32 | T::F64)
}

fn has_arithmetic(expr: &Expr) -> bool {
    matches!(expr, Expr::BinOp { .. }) || expr.value_parts().into_iter().any(has_arithmetic)
}

/// Refuse arithmetic whose result depends on the backend: a decimal with a
/// float loses digits, SQLite divides whole decimals as integers and cuts both
/// sides of `%` to integers.
fn check_arithmetic(b: &Sql<'_>, expr: &Expr) -> Result<(), SqlError> {
    use crate::core::FieldType as T;
    if let Expr::BinOp { left, op, right } = expr {
        let types = [expr_type(b, left), expr_type(b, right)];
        let decimal = types.contains(&Some(T::Decimal));
        if decimal && (types.contains(&Some(T::F32)) || types.contains(&Some(T::F64))) {
            return Err(SqlError::Arithmetic {
                reason: "a decimal and a float in one formula; `cast` one of them",
            });
        }
        if decimal && matches!(op, BinOp::Div) {
            return Err(SqlError::Arithmetic {
                reason: "`/` on a decimal; use `decimal_div`",
            });
        }
        if matches!(op, BinOp::Mod) && types.iter().flatten().any(|t| !is_int(*t)) {
            return Err(SqlError::Arithmetic {
                reason: "`%` takes only whole numbers; for the cents of a price: \
                         `cast(round(price * 100), FieldType::I64) % 100`",
            });
        }
    }
    let mut parts = expr.value_parts().into_iter();
    parts.try_for_each(|e| check_arithmetic(b, e))
}

/// `expr` with its small integers as BIGINT: PostgreSQL multiplies two
/// `INTEGER`s in 32 bits.
fn widen_ints(b: &Sql<'_>, expr: &Expr) -> Expr {
    use crate::core::FieldType as T;
    use crate::core::ScalarFn as F;
    let wide = |e: &Expr| widen_ints(b, e);
    match expr {
        Expr::Literal(SqlValue::I16(n)) => Expr::Literal(SqlValue::I64(i64::from(*n))),
        Expr::Literal(SqlValue::I32(n)) => Expr::Literal(SqlValue::I64(i64::from(*n))),
        // PostgreSQL shifts by an `INTEGER` only.
        Expr::BinOp { left, op, right } if matches!(op, BinOp::BitShl | BinOp::BitShr) => {
            let by = if expr_type(b, right) == Some(T::I64) {
                Box::new(Expr::Cast {
                    expr: right.clone(),
                    ty: T::I32,
                })
            } else {
                right.clone()
            };
            Expr::BinOp {
                left: Box::new(wide(left)),
                op: *op,
                right: by,
            }
        }
        Expr::BinOp { left, op, right }
            if op.is_bitwise()
                || matches!(
                    op,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
                ) =>
        {
            Expr::BinOp {
                left: Box::new(wide(left)),
                op: *op,
                right: Box::new(wide(right)),
            }
        }
        Expr::Case { branches, default } => Expr::Case {
            branches: branches
                .iter()
                .map(|b| CaseBranch::new(b.condition.clone(), wide(&b.then)))
                .collect(),
            default: default.as_deref().map(|d| Box::new(wide(d))),
        },
        Expr::Function { kind, args }
            if matches!(
                kind,
                F::Abs | F::NullIf | F::Coalesce | F::Greatest | F::Least
            ) =>
        {
            Expr::Function {
                kind: *kind,
                args: args.iter().map(wide).collect(),
            }
        }
        // PostgreSQL gives a float for the floor of an integer.
        Expr::Function { kind, args } if matches!(kind, F::Floor | F::Ceil) => match &args[..] {
            [n] if expr_type(b, n).is_some_and(is_int) => wide(n),
            _ => Expr::Function {
                kind: *kind,
                args: args.iter().map(wide).collect(),
            },
        },
        _ if matches!(expr_type(b, expr), Some(T::I16 | T::I32)) => Expr::Cast {
            expr: Box::new(expr.clone()),
            ty: T::I64,
        },
        _ => expr.clone(),
    }
}

/// Emit one aggregate expression, recursing through the `Filtered`
/// and `Coalesced` wrappers.
///
/// PG and SQLite 3.30+ get a native `FILTER (WHERE …)`; MySQL gets
/// `<agg>(CASE WHEN … THEN <arg> END)` instead. `Coalesced` is
/// `COALESCE(<inner>, <default>)` on every dialect.
fn write_aggregate_expr(
    b: &mut Sql<'_>,
    expr: &AggregateExpr,
    model: &'static ModelSchema,
) -> Result<(), SqlError> {
    match expr {
        AggregateExpr::Coalesced { inner, default } => {
            if matches!(inner.as_ref(), AggregateExpr::Coalesced { .. }) {
                return Err(SqlError::NestedAggregateWrapper {
                    wrapper: "Coalesced",
                });
            }
            b.sql.push_str("COALESCE(");
            write_aggregate_expr(b, inner, model)?;
            b.sql.push_str(", ");
            let cast = aggregate_column(inner).and_then(|c| null_cast_for(b.d, model, c));
            b.push_param_typed(default.clone(), cast);
            b.sql.push(')');
            Ok(())
        }
        AggregateExpr::Filtered { inner, filter } => {
            let filter = Some((filter, model));
            match inner.as_ref() {
                AggregateExpr::CountAll => write_total(b, AggFunc::Count, false, None, filter),
                AggregateExpr::Agg {
                    func,
                    arg,
                    distinct,
                } => write_total(b, *func, *distinct, Some(arg), filter),
                // PG allows FILTER for an aggregate over a window but not for
                // a ranking one, and the writer does not know which it has.
                AggregateExpr::Window(_) => Err(SqlError::NestedAggregateWrapper {
                    wrapper: "Filtered(Window)",
                }),
                AggregateExpr::ArrayAgg { .. }
                | AggregateExpr::StringAgg { .. }
                | AggregateExpr::JsonbAgg { .. } => Err(SqlError::NestedAggregateWrapper {
                    wrapper: "Filtered(PG-aggregate)",
                }),
                AggregateExpr::RelatedAggregate(_) => Err(SqlError::NestedAggregateWrapper {
                    wrapper: "Filtered(RelatedAggregate)",
                }),
                AggregateExpr::Filtered { .. } => Err(SqlError::NestedAggregateWrapper {
                    wrapper: "Filtered",
                }),
                AggregateExpr::Coalesced { .. } => Err(SqlError::NestedAggregateWrapper {
                    wrapper: "Filtered(Coalesced)",
                }),
            }
        }
        AggregateExpr::CountAll => write_total(b, AggFunc::Count, false, None, None),
        AggregateExpr::Agg {
            func,
            arg,
            distinct,
        } => write_total(b, *func, *distinct, Some(arg), None),
        AggregateExpr::Window(w) => write_window_expr(b, w),
        AggregateExpr::ArrayAgg { column, distinct } => {
            if b.d.kind() != DialectKind::Postgres {
                return Err(SqlError::AggregateNotSupportedInDialect {
                    aggregate: "array_agg",
                    dialect: b.d.name(),
                });
            }
            b.sql.push_str("array_agg(");
            if *distinct {
                b.sql.push_str("DISTINCT ");
            }
            b.write_scope_col(column);
            b.sql.push(')');
            Ok(())
        }
        AggregateExpr::StringAgg {
            column,
            delimiter,
            distinct,
            order_by,
        } => {
            // A DISTINCT aggregate may only ORDER BY the aggregated
            // column. PG requires this; we apply it everywhere.
            if *distinct && order_by.iter().any(|o| o.column != *column) {
                return Err(SqlError::AggregateNotSupportedInDialect {
                    aggregate: "string_agg(DISTINCT) ORDER BY a non-aggregated column",
                    dialect: b.d.name(),
                });
            }
            let order_sql = render_agg_order_by(b, order_by);
            // `string_agg` on PG, `GROUP_CONCAT` on MySQL,
            // `group_concat` on SQLite.
            match b.d.kind() {
                DialectKind::Mysql => {
                    // `SEPARATOR` takes no bound parameter, so the
                    // delimiter is inlined as a quoted literal.
                    // ORDER BY goes before SEPARATOR.
                    b.set_statement_var(StatementVar::group_concat_cap());
                    b.sql.push_str("GROUP_CONCAT(");
                    if *distinct {
                        b.sql.push_str("DISTINCT ");
                    }
                    b.write_scope_col(column);
                    b.sql.push_str(&order_sql);
                    b.sql.push_str(" SEPARATOR ");
                    b.sql.push_str(&b.d.quote_literal(delimiter));
                    b.sql.push(')');
                }
                DialectKind::Sqlite => {
                    // A SQLite DISTINCT aggregate takes exactly one
                    // argument, so DISTINCT works only with the
                    // default ',' separator. ORDER BY inside the
                    // aggregate needs SQLite 3.44+.
                    if *distinct {
                        if delimiter.as_str() != "," {
                            return Err(SqlError::AggregateNotSupportedInDialect {
                                aggregate: "string_agg(DISTINCT) with a custom delimiter (SQLite group_concat DISTINCT takes one arg)",
                                dialect: b.d.name(),
                            });
                        }
                        b.sql.push_str("group_concat(DISTINCT ");
                        b.write_scope_col(column);
                        b.sql.push_str(&order_sql);
                        b.sql.push(')');
                    } else {
                        b.sql.push_str("group_concat(");
                        b.write_scope_col(column);
                        b.sql.push_str(", ");
                        b.push_param(SqlValue::String(delimiter.clone()));
                        b.sql.push_str(&order_sql);
                        b.sql.push(')');
                    }
                }
                // Postgres: the standard form. ORDER BY goes after the
                // delimiter, inside the parens.
                DialectKind::Postgres => {
                    b.sql.push_str("string_agg(");
                    if *distinct {
                        b.sql.push_str("DISTINCT ");
                    }
                    b.write_scope_col(column);
                    b.sql.push_str(", ");
                    b.push_param(SqlValue::String(delimiter.clone()));
                    b.sql.push_str(&order_sql);
                    b.sql.push(')');
                }
            }
            Ok(())
        }
        AggregateExpr::JsonbAgg { column } => {
            if b.d.kind() != DialectKind::Postgres {
                return Err(SqlError::AggregateNotSupportedInDialect {
                    aggregate: "jsonb_agg",
                    dialect: b.d.name(),
                });
            }
            b.sql.push_str("jsonb_agg(");
            b.write_scope_col(column);
            b.sql.push(')');
            Ok(())
        }
        // A correlated aggregate over a child table. The subquery
        // writer pushes the child's scope frame, and the inner
        // `OuterRef` reads the parent frame pushed above, so the
        // correlation resolves the same on every dialect. Any cast
        // is applied inside the subquery.
        AggregateExpr::RelatedAggregate(e) => write_expr(b, e, None),
    }
}

/// The column an aggregate refers to, looking through wrappers.
/// `None` when there is none, as for `COUNT(*)`.
fn aggregate_column(expr: &AggregateExpr) -> Option<&'static str> {
    match expr {
        AggregateExpr::CountAll => None,
        AggregateExpr::Agg { arg, .. } => match **arg {
            Expr::Column(c) => Some(c),
            _ => None,
        },
        AggregateExpr::ArrayAgg { column, .. }
        | AggregateExpr::StringAgg { column, .. }
        | AggregateExpr::JsonbAgg { column } => Some(column),
        AggregateExpr::Filtered { inner, .. } | AggregateExpr::Coalesced { inner, .. } => {
            aggregate_column(inner)
        }
        AggregateExpr::Window(w) => w.args.iter().find_map(|a| match a {
            Expr::Column(c) => Some(*c),
            _ => None,
        }),
        // The column is on the child table inside the subquery, so
        // there is no outer column to report.
        AggregateExpr::RelatedAggregate(_) => None,
    }
}

// ---- INSERT ----

pub(super) fn write_insert(b: &mut Sql<'_>, query: Cow<'_, InsertQuery>) -> Result<(), SqlError> {
    if query.columns.is_empty() && query.returning.is_empty() {
        return Err(SqlError::EmptyInsert);
    }
    let (query, values) = split_values(query);
    write_insert_values(b, &query, values.into(), None)?;
    write_returning(b, &query.returning)
}

/// `insert`'s row, written only when `gate` changed one: one statement, on a
/// dialect with data-modifying CTEs. `gate` stays what it is, its binds first.
///
/// # Errors
/// [`SqlError::FeatureNotSupportedInDialect`] on another dialect, or for an
/// insert with `RETURNING` or `ON CONFLICT`; else as an insert.
#[cfg(feature = "jobs-postgres")]
pub(crate) fn compile_insert_if_changed(
    d: &dyn Dialect,
    gate: &crate::core::RowChange,
    insert: InsertQuery,
) -> Result<CompiledStatement, SqlError> {
    const GATE: &str = "_rustango_gate";
    let plain = insert.returning.is_empty() && insert.on_conflict.is_none();
    if !d.supports_dml_in_cte() || !plain {
        return Err(SqlError::FeatureNotSupportedInDialect {
            feature: "an insert gated by a write in one statement",
            dialect: d.name(),
        });
    }
    if insert.columns.is_empty() {
        return Err(SqlError::EmptyInsert);
    }
    let mut b = Sql::new(d);
    b.sql.push_str("WITH ");
    b.write_ident(GATE);
    b.sql.push_str(" AS (");
    queue::write_change(&mut b, gate)?;
    b.sql.push_str(" RETURNING 1) ");
    let (insert, values) = split_values(Cow::<InsertQuery>::Owned(insert));
    write_insert_values(&mut b, &insert, values.into(), Some(GATE))?;
    b.finish()
}

/// Take the lock an insert into `model`'s table needs, or fail at once
/// (55P03): PostgreSQL's way to bound a later insert's wait for it. `None`
/// where a statement carries its own limit ([`InsertQuery::table_lock_wait`]).
#[cfg(feature = "jobs-postgres")]
pub(crate) fn compile_insert_lock(
    d: &dyn Dialect,
    model: &'static ModelSchema,
) -> Result<Option<CompiledStatement>, SqlError> {
    if d.kind() != DialectKind::Postgres {
        return Ok(None);
    }
    let mut b = Sql::new(d);
    b.sql.push_str("LOCK TABLE ");
    b.write_model_target(model);
    b.sql.push_str(" IN ROW EXCLUSIVE MODE NOWAIT");
    b.finish().map(Some)
}

/// [`write_insert`] without `RETURNING`: MySQL reads the id from the reply.
#[cfg(feature = "mysql")]
pub(super) fn write_insert_rows(
    b: &mut Sql<'_>,
    query: Cow<'_, InsertQuery>,
) -> Result<(), SqlError> {
    let (query, values) = split_values(query);
    write_insert_values(b, &query, values.into(), None)
}

/// The INSERT of `query`, binding `values` in place of `query.values`; once
/// per row of `from` when given.
fn write_insert_values(
    b: &mut Sql<'_>,
    query: &InsertQuery,
    values: Values<'_>,
    from: Option<&str>,
) -> Result<(), SqlError> {
    b.limit_table_lock_wait(query.table_lock_wait)?;
    let n_values = values.len();
    if query.columns.len() != n_values {
        return Err(SqlError::InsertShapeMismatch {
            columns: query.columns.len(),
            values: n_values,
        });
    }

    b.sql.push_str("INSERT INTO ");
    b.write_model_target(query.model);

    if query.columns.is_empty() {
        b.sql.push_str(b.d.default_values_clause());
    } else {
        b.sql.push_str(" (");
        let mut first = true;
        for col in &query.columns {
            if !first {
                b.sql.push_str(", ");
            }
            first = false;
            b.write_ident(col);
        }
        b.sql.push_str(if from.is_some() {
            ") SELECT "
        } else {
            ") VALUES ("
        });
        let mut first = true;
        for (col, value) in query.columns.iter().zip(values) {
            if !first {
                b.sql.push_str(", ");
            }
            first = false;
            let cast = null_cast_for(b.d, query.model, col);
            b.push_param_typed(value, cast);
        }
        match from {
            Some(from) => {
                b.sql.push_str(" FROM ");
                b.write_ident(from);
            }
            None => b.sql.push(')'),
        }
    }

    if let Some(conflict) = &query.on_conflict {
        write_on_conflict(b, query.model, &query.columns, &query.generated, conflict)?;
    }
    Ok(())
}

/// The conflict clause of an INSERT. A `DoUpdate` with no columns has no SET to write.
fn write_on_conflict(
    b: &mut Sql<'_>,
    model: &ModelSchema,
    columns: &[&'static str],
    generated: &[&str],
    conflict: &ConflictClause,
) -> Result<(), SqlError> {
    if let ConflictClause::DoUpdate { update_columns, .. } = conflict {
        if update_columns.is_empty() {
            return Err(SqlError::EmptyUpdateSet);
        }
    }
    let set = caller_set(columns, generated);
    b.d.write_conflict_clause(&mut b.sql, model, &set, conflict)
}

/// The bound columns whose value the caller chose, not the writer.
fn caller_set(columns: &[&'static str], generated: &[&str]) -> Vec<&'static str> {
    columns
        .iter()
        .copied()
        .filter(|c| !generated.contains(c))
        .collect()
}

// ---- BULK INSERT ----

pub(super) fn write_bulk_insert(
    b: &mut Sql<'_>,
    query: Cow<'_, BulkInsertQuery>,
) -> Result<(), SqlError> {
    if query.rows.is_empty() {
        return Err(SqlError::EmptyBulkInsert);
    }
    if query.columns.is_empty() && query.returning.is_empty() {
        return Err(SqlError::EmptyInsert);
    }
    for row in &query.rows {
        if row.len() != query.columns.len() {
            return Err(SqlError::InsertShapeMismatch {
                columns: query.columns.len(),
                values: row.len(),
            });
        }
    }
    let n_rows = query.rows.len();
    let (query, rows) = split_values(query);
    let rows = ValueRows::from(rows);

    b.sql.push_str("INSERT INTO ");
    b.write_model_target(query.model);

    if query.columns.is_empty() {
        let pk = query
            .returning
            .first()
            .copied()
            .ok_or(SqlError::EmptyInsert)?;
        let cell = query
            .model
            .field_by_column(pk)
            .map_or("DEFAULT", |f| b.d.default_pk_cell(f));
        b.sql.push_str(" (");
        b.write_ident(pk);
        b.sql.push_str(") VALUES ");
        let mut first_row = true;
        for _ in 0..n_rows {
            if !first_row {
                b.sql.push_str(", ");
            }
            first_row = false;
            b.sql.push('(');
            b.sql.push_str(cell);
            b.sql.push(')');
        }
    } else {
        b.sql.push_str(" (");
        let mut first = true;
        for col in &query.columns {
            if !first {
                b.sql.push_str(", ");
            }
            first = false;
            b.write_ident(col);
        }
        b.sql.push_str(") VALUES ");

        let casts = null_casts(b.d, query.model, &query.columns);
        let mut first_row = true;
        for row in rows {
            if !first_row {
                b.sql.push_str(", ");
            }
            first_row = false;
            b.sql.push('(');
            let mut first_v = true;
            for (cast, value) in casts.iter().zip(row) {
                if !first_v {
                    b.sql.push_str(", ");
                }
                first_v = false;
                b.push_param_typed(value, *cast);
            }
            b.sql.push(')');
        }
    }

    if let Some(conflict) = &query.on_conflict {
        write_on_conflict(b, query.model, &query.columns, &query.generated, conflict)?;
    }

    write_returning(b, &query.returning)?;
    Ok(())
}

// ---- UPDATE ----

pub(super) fn write_update(b: &mut Sql<'_>, query: &UpdateQuery) -> Result<(), SqlError> {
    if query.set.is_empty() {
        return Err(SqlError::EmptyUpdateSet);
    }
    b.limit_table_lock_wait(query.table_lock_wait)?;
    b.scope_stack.push(Scope::plain(query.model));
    b.dml_target = Some(query.model.table);
    let r = (|| {
        b.sql.push_str("UPDATE ");
        b.write_model_target(query.model);
        write_set(b, query.model, &query.set)?;
        write_where(b, &query.where_clause, Some(query.model))?;
        Ok(())
    })();
    b.scope_stack.pop();
    r
}

/// `query` with `RETURNING <returning>`; refused where the dialect has none.
pub(crate) fn compile_update_returning(
    d: &dyn Dialect,
    query: &UpdateQuery,
    returning: &[&'static str],
) -> Result<CompiledStatement, SqlError> {
    let mut b = Sql::new(d);
    write_update(&mut b, query)?;
    write_returning(&mut b, returning)?;
    b.finish()
}

/// ` SET <column> = <value>, …`.
fn write_set(
    b: &mut Sql<'_>,
    model: &'static ModelSchema,
    set: &[Assignment],
) -> Result<(), SqlError> {
    // MySQL assigns left to right, so an expression sees columns assigned
    // before it; the others read the row's old values.
    let set = if b.d.kind() == DialectKind::Mysql {
        old_value_order(set, model.table, b.d.name())?
    } else {
        set.iter().collect()
    };
    b.sql.push_str(" SET ");
    for (i, assignment) in set.into_iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        b.write_ident(assignment.column);
        b.sql.push_str(" = ");
        let cast = null_cast_for(b.d, model, assignment.column);
        write_expr(b, &assignment.value, cast)?;
    }
    Ok(())
}

/// `set` ordered so each column is assigned after every expression that
/// reads its old value; unchanged when none does.
fn old_value_order<'a>(
    set: &'a [Assignment],
    table: &'static str,
    dialect: &'static str,
) -> Result<Vec<&'a Assignment>, SqlError> {
    let reads: Vec<Vec<&'static str>> = set
        .iter()
        .map(|a| TargetReads::of(table, &a.value))
        .collect();
    let mut left: Vec<usize> = (0..set.len()).collect();
    let mut order = Vec::with_capacity(set.len());
    while !left.is_empty() {
        // A self-read (`n = n + 1`) is fine: it sees the old value anyway.
        let next = left.iter().position(|&i| {
            left.iter()
                .all(|&j| j == i || !reads[j].contains(&set[i].column))
        });
        let Some(pos) = next else {
            return Err(SqlError::OpNotSupportedInDialect {
                op: "UPDATE SET expressions that read each other's columns (a swap)",
                dialect,
            });
        };
        order.push(&set[left.remove(pos)]);
    }
    Ok(order)
}

/// Collects the columns of the updated table an expression reads, its
/// subqueries included. A name too many only keeps an order; one too few
/// stores a wrong value. No `_` arm and no `..`: a new variant or query part
/// does not compile until it is read here.
struct TargetReads {
    table: &'static str,
    /// `table` is a join's alias: only `<alias>.<col>` reads it.
    joined: bool,
    /// Inside a subquery, a bare column is the subquery's own.
    inner: bool,
    cols: Vec<&'static str>,
}

impl TargetReads {
    fn of(table: &'static str, expr: &Expr) -> Vec<&'static str> {
        let mut reads = Self {
            table,
            joined: false,
            inner: false,
            cols: Vec::new(),
        };
        reads.expr(expr);
        reads.cols
    }

    /// Whether `read` meets a column of the join named `alias`.
    fn meets_join(alias: &'static str, read: impl FnOnce(&mut Self)) -> bool {
        let mut reads = Self {
            table: alias,
            joined: true,
            inner: true,
            cols: Vec::new(),
        };
        read(&mut reads);
        !reads.cols.is_empty()
    }

    fn bare(&mut self, column: &'static str) {
        if !self.inner {
            self.cols.push(column);
        }
    }

    fn bares(&mut self, columns: &[&'static str]) {
        columns.iter().for_each(|c| self.bare(c));
    }

    fn expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Literal(_) => {}
            Expr::Column(c) => self.bare(c),
            Expr::AliasedColumn { alias, column } => {
                if *alias == self.table {
                    self.cols.push(column);
                }
            }
            Expr::OuterRef(c) => {
                if !self.joined {
                    self.cols.push(c);
                }
            }
            Expr::BinOp { left, op: _, right } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Function { kind: _, args } => args.iter().for_each(|a| self.expr(a)),
            Expr::Cast { expr, ty: _ } => self.expr(expr),
            Expr::JsonPath {
                source,
                path: _,
                as_: _,
            } => self.expr(source),
            Expr::Case { branches, default } => {
                for br in branches {
                    self.filter(&br.condition);
                    self.expr(&br.then);
                }
                if let Some(d) = default {
                    self.expr(d);
                }
            }
            Expr::Subquery(q) => self.select(q),
            Expr::AggregateSubquery(q) => self.aggregate_query(q),
            Expr::RelAggregate {
                kind: _,
                column: _,
                table: _,
                correlation,
            } => self.correlation(correlation),
            Expr::Window(w) => self.window(w),
            Expr::Aggregate(a) => self.aggregate(a),
        }
    }

    fn filter(&mut self, w: &WhereExpr) {
        match w {
            WhereExpr::Predicate(f) => self.bare(f.column),
            WhereExpr::ColumnCompare(cf) => {
                self.bare(cf.column);
                self.expr(&cf.rhs);
            }
            WhereExpr::ExprCompare { lhs, op: _, rhs } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            WhereExpr::And(v) | WhereExpr::Or(v) | WhereExpr::Xor(v) => {
                v.iter().for_each(|w| self.filter(w));
            }
            WhereExpr::Not(inner) => self.filter(inner),
            WhereExpr::Exists(q) | WhereExpr::NotExists(q) => self.select(q),
            WhereExpr::InSubquery {
                column,
                negated: _,
                subquery,
            } => {
                self.bare(column);
                self.select(subquery);
            }
            WhereExpr::RelExists {
                table: _,
                correlation,
                negated: _,
            } => self.correlation(correlation),
        }
    }

    fn correlation(&mut self, c: &RelCorrelation) {
        use crate::core::RelCorrelation as C;
        match c {
            C::Fk { outer_column, .. } | C::Membership { outer_column, .. } => {
                self.bare(outer_column);
            }
        }
    }

    fn window(&mut self, w: &WindowExpr) {
        w.args.iter().for_each(|a| self.expr(a));
        self.bares(&w.partition_by);
        w.order_by.iter().for_each(|o| self.bare(o.column));
    }

    fn aggregate(&mut self, a: &AggregateExpr) {
        match a {
            AggregateExpr::CountAll => {}
            AggregateExpr::Agg {
                func: _,
                arg,
                distinct: _,
            } => self.expr(arg),
            AggregateExpr::ArrayAgg {
                column: c,
                distinct: _,
            }
            | AggregateExpr::JsonbAgg { column: c } => self.bare(c),
            AggregateExpr::StringAgg {
                column,
                delimiter: _,
                distinct: _,
                order_by,
            } => {
                self.bare(column);
                order_by.iter().for_each(|o| self.bare(o.column));
            }
            AggregateExpr::Filtered { inner, filter } => {
                self.aggregate(inner);
                self.filter(filter);
            }
            AggregateExpr::Coalesced { inner, default: _ } => self.aggregate(inner),
            AggregateExpr::Window(w) => self.window(w),
            AggregateExpr::RelatedAggregate(e) => self.expr(e),
        }
    }

    fn order(&mut self, items: &[OrderItem]) {
        for item in items {
            match item {
                OrderItem::Column { column, .. } => self.bare(column),
                OrderItem::Expr { expr, .. } => self.expr(expr),
                OrderItem::Random => {}
            }
        }
    }

    /// Run `f` as inside a subquery.
    fn nested(&mut self, f: impl FnOnce(&mut Self)) {
        let prev = mem::replace(&mut self.inner, true);
        f(self);
        self.inner = prev;
    }

    fn select(&mut self, q: &SelectQuery) {
        self.nested(|r| {
            r.parts(q);
            r.order(&q.compound_order_by);
            q.compound.iter().for_each(|b| r.select(&b.query));
        });
    }

    /// What `q` reads apart from its set operation.
    fn parts(&mut self, q: &SelectQuery) {
        let SelectQuery {
            model: _,
            where_clause,
            search: _,
            joins,
            subquery_joins,
            order_by,
            limit: _,
            offset: _,
            lock_mode: _,
            // Read by `select`.
            compound: _,
            projection: _,
            distinct: _,
            compound_order_by: _,
            compound_limit: _,
            compound_offset: _,
            select_related: _,
            run_time_limit: _,
            computed,
            index_hint: _,
        } = q;
        self.filter(where_clause);
        joins.iter().for_each(|j| self.filter(&j.on));
        for j in subquery_joins {
            match &j.subquery {
                DerivedSource::Select(q) => self.select(q),
                DerivedSource::Aggregate(q) => self.aggregate_query(q),
            }
            self.filter(&j.on);
        }
        self.order(order_by);
        computed.iter().for_each(|e| self.expr(e));
    }

    fn aggregate_query(&mut self, q: &AggregateQuery) {
        let AggregateQuery {
            model: _,
            joins,
            where_clause,
            group_by: _,
            group_by_exprs,
            aggregates,
            aliases,
            having,
            order_by,
            limit: _,
            offset: _,
            source,
        } = q;
        self.nested(|r| {
            joins.iter().for_each(|j| r.filter(&j.on));
            r.filter(where_clause);
            group_by_exprs.iter().for_each(|g| r.expr(&g.expr));
            let exprs = aggregates.iter().chain(aliases);
            exprs.for_each(|(_, a)| r.aggregate(a));
            if let Some(h) = having {
                r.filter(h);
            }
            r.order(order_by);
            if let Some(s) = source {
                r.select(s);
            }
        });
    }
}

/// Put back at the front of `q` each of the relation `joins` that `q` itself
/// reads by its alias, not its set-op branches, without its columns.
pub(crate) fn keep_read_joins(q: &mut SelectQuery, joins: Vec<crate::core::Join>) {
    // Last first: a hop's `ON` reads the one before it.
    for mut join in joins.into_iter().rev() {
        let alias = join.alias;
        if let Some(at) = q.joins.iter().position(|j| j.alias == alias) {
            let early = |r: &mut TargetReads| q.joins[..at].iter().for_each(|j| r.filter(&j.on));
            if TargetReads::meets_join(alias, early) {
                q.joins[..=at].rotate_right(1);
            }
        } else if TargetReads::meets_join(alias, |r| r.parts(q)) {
            join.project.clear();
            q.joins.insert(0, join);
        }
    }
}

/// Write a [`crate::core::Expr`], the right-hand-side form behind
/// `F()` column references and arithmetic. A literal goes through
/// [`Sql::push_param_typed`], so NULL casts still fire; a `Column`
/// becomes a quoted ident; a `BinOp` becomes `(<left> <op> <right>)`.
fn write_expr(b: &mut Sql<'_>, expr: &Expr, cast: Option<BindCast>) -> Result<(), SqlError> {
    use crate::core::BinOp as BO;
    // A date bucket writes its source twice, so nested ones double.
    if b.too_long() {
        return Ok(());
    }
    if let Some(keys) = &b.group_keys {
        let key = keys.keys.iter().find(|(e, _, _)| e == expr);
        if let Some((_, text, _)) = key.filter(|_| keys.depth == b.scope_stack.len()) {
            b.sql.push_str(text);
            return Ok(());
        }
    }
    match expr {
        Expr::Literal(v) => {
            b.push_param_typed(v.clone(), cast);
            Ok(())
        }
        Expr::Column(name) => {
            b.write_scope_col(name);
            Ok(())
        }
        Expr::BinOp { left, op, right } => {
            // SQLite has no bitwise XOR.
            if matches!(op, BO::BitXor) && b.d.kind() == DialectKind::Sqlite {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "BitXor",
                    dialect: b.d.name(),
                });
            }
            // pgvector distance operators are Postgres-only.
            if matches!(op, BO::L2Distance | BO::CosineDistance | BO::InnerProduct)
                && b.d.kind() != DialectKind::Postgres
            {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: match op {
                        BO::L2Distance => "<-> (pgvector L2 distance)",
                        BO::CosineDistance => "<=> (pgvector cosine distance)",
                        _ => "<#> (pgvector inner product)",
                    },
                    dialect: b.d.name(),
                });
            }
            // SQLite keeps a whole decimal as an integer: `/` would cut the
            // rest off, and `%` cuts both sides.
            let sqlite = b.d.kind() == DialectKind::Sqlite;
            let any = |test: fn(FieldType) -> bool| {
                [left, right]
                    .into_iter()
                    .any(|e| expr_type(b, e).is_some_and(test))
            };
            if sqlite && matches!(op, BO::Mod) && any(is_fraction) {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "`%` on a decimal or a float",
                    dialect: b.d.name(),
                });
            }
            let real = sqlite && matches!(op, BO::Div) && any(|t| t == FieldType::Decimal);
            // MySQL's bit operators give an unsigned number.
            let signed = b.in_number
                && op.is_bitwise()
                && b.d.kind() == DialectKind::Mysql
                && is_int_expr(b, expr);
            if signed {
                b.sql.push_str("CAST(");
            }
            b.sql.push('(');
            // Nested casts only apply at the literal leaf — clear here
            // so an outer NULL cast doesn't bleed into the operand.
            if real {
                b.sql.push_str("CAST(");
            }
            write_expr(b, left, None)?;
            if real {
                b.sql.push_str(" AS REAL)");
            }
            b.sql.push(' ');
            b.sql.push_str(match op {
                BO::Add => "+",
                BO::Sub => "-",
                BO::Mul => "*",
                // MySQL's `/` returns a decimal even for two integers.
                BO::Div if b.d.kind() == DialectKind::Mysql && is_int_expr(b, expr) => "DIV",
                BO::Div => "/",
                BO::Mod => "%",
                BO::BitAnd => "&",
                BO::BitOr => "|",
                // PG spells XOR `#`, MySQL `^`.
                BO::BitXor => {
                    if b.d.kind() == DialectKind::Postgres {
                        "#"
                    } else {
                        "^"
                    }
                }
                BO::BitShl => "<<",
                BO::BitShr => ">>",
                BO::L2Distance => "<->",
                BO::CosineDistance => "<=>",
                BO::InnerProduct => "<#>",
            });
            b.sql.push(' ');
            write_expr(b, right, None)?;
            b.sql.push(')');
            if signed {
                b.sql.push_str(" AS SIGNED)");
            }
            Ok(())
        }
        Expr::Function { kind, args } => write_function(b, *kind, args),
        Expr::Cast { expr, ty } => write_cast(b, expr, *ty),
        Expr::Case { branches, default } => write_case(b, branches, default.as_deref(), cast),
        Expr::Subquery(inner) => {
            // `write_select` pushes its own scope frame, so a nested
            // `OuterRef` finds the right enclosing model. A plain
            // subquery is not an aggregating query, so turn the
            // aggregate gate off across the boundary.
            b.sql.push('(');
            let prev = b.aggregate_allowed;
            b.aggregate_allowed = false;
            let r = write_select(b, inner);
            b.aggregate_allowed = prev;
            r?;
            b.sql.push(')');
            Ok(())
        }
        Expr::AggregateSubquery(inner) => {
            // A correlated scalar aggregate, e.g.
            // `(SELECT COUNT(*) FROM … WHERE … = OuterRef)`.
            // `write_aggregate` pushes the child's scope frame, so the
            // inner `OuterRef` resolves to the parent query. Its
            // aggregate is written by the projection, not the gated
            // `Expr::Aggregate` path, so turn the gate off here too.
            b.sql.push('(');
            let prev = b.aggregate_allowed;
            b.aggregate_allowed = false;
            let r = write_aggregate(b, inner);
            b.aggregate_allowed = prev;
            r?;
            b.sql.push(')');
            Ok(())
        }
        Expr::RelAggregate {
            kind,
            column,
            table,
            correlation,
        } => {
            use crate::core::RelAggKind;
            // `(SELECT <kind>(<col>) FROM <table> WHERE <correlation>)`
            // over a relation table, such as an M2M junction. SUM and
            // AVG get the decoder cast; MAX, MIN and COUNT need none.
            let col_sql = |c: Option<&'static str>, k: &'static str| -> Result<String, SqlError> {
                c.map(|c| b.d.quote_ident(c))
                    .ok_or(SqlError::RelAggregateMissingColumn { kind: k })
            };
            let agg = match kind {
                RelAggKind::Count => "COUNT(*)".to_string(),
                RelAggKind::Sum => {
                    let bare = format!("SUM({})", col_sql(*column, "SUM")?);
                    // The relation table has no scope frame; find its model by name.
                    let ty = ModelEntry::for_table(table)
                        .and_then(|e| e.schema.field_by_column((*column)?))
                        .map(|f| f.ty);
                    match sum_cast(ty) {
                        Some(kind) => apply_agg_cast(b.d, kind, &bare),
                        None => bare,
                    }
                }
                RelAggKind::Avg => {
                    b.d.cast_aggregate_to_float(&format!("AVG({})", col_sql(*column, "AVG")?))
                }
                RelAggKind::Max => format!("MAX({})", col_sql(*column, "MAX")?),
                RelAggKind::Min => format!("MIN({})", col_sql(*column, "MIN")?),
            };
            b.sql.push_str("(SELECT ");
            b.sql.push_str(&agg);
            b.sql.push_str(" FROM ");
            write_rel_correlation(b, table, correlation)?;
            b.sql.push(')');
            Ok(())
        }
        Expr::OuterRef(col) => {
            // The top frame is this subquery; the one below it is the
            // enclosing query the `OuterRef` points at.
            let len = b.scope_stack.len();
            if len < 2 {
                return Err(SqlError::OuterRefOutsideSubquery { column: col });
            }
            let outer = b.scope_stack[len - 2];
            b.read_outer(len - 1);
            push_qualified(b.d, &mut b.sql, Some(outer.name), col);
            Ok(())
        }
        Expr::AliasedColumn { alias, column } => {
            // An explicit `<alias>.<col>`, written as given unless the
            // join lives inside a derived table.
            match &b.derived_joins {
                Some(dj) if dj.depth == b.scope_stack.len() && dj.aliases.contains(alias) => {
                    let label = joins::joined_label(alias, column);
                    push_qualified(b.d, &mut b.sql, Some(dj.table), &label);
                }
                _ => {
                    let alias = b.alias_ref(alias);
                    let (alias, column) = (named(b.columns, &alias), named(b.columns, column));
                    push_qualified(b.d, &mut b.sql, Some(alias), column);
                }
            }
            Ok(())
        }
        Expr::Window(w) => write_window_expr(b, w),
        Expr::Aggregate(agg) => {
            // Databases reject an aggregate in WHERE, UPDATE SET,
            // JOIN ON, GROUP BY, RETURNING and a plain SELECT list,
            // so refuse to write one there.
            if !b.aggregate_allowed {
                return Err(SqlError::AggregateOutsideAggregateContext);
            }
            // The aggregate writer needs a model for the COALESCE
            // cast lookup; the top scope frame is the right one.
            let model = b
                .scope_model()
                .expect("Expr::Aggregate emitted outside any scope frame");
            write_aggregate_expr(b, agg, model)
        }
        Expr::JsonPath { source, path, as_ } => write_json_path(b, source, path, *as_),
    }
}

/// `CAST(x AS t)`. Only the type token differs, but for a date, a time and a
/// whole number: those give the same value on every backend.
fn write_cast(b: &mut Sql<'_>, expr: &Expr, ty: FieldType) -> Result<(), SqlError> {
    let ty_token = b.d.cast_type(ty).ok_or(SqlError::OpNotSupportedInDialect {
        op: "CAST: dialect cannot map this FieldType",
        dialect: b.d.name(),
    })?;
    // Nothing to bind: the type is all a cast NULL says.
    let null = matches!(expr, Expr::Literal(SqlValue::Null));
    let is = match expr {
        Expr::Aggregate(total) => {
            value_type::total_type(total, &|alias, name| find_column(b, alias, name)).map(|t| t.ty)
        }
        _ => expr_type(b, expr),
    };
    // SQLite has no date type: a cast would keep the whole text. A plain date
    // or time stays as it is stored, microseconds and all.
    match (b.d.kind(), ty) {
        _ if null || is == Some(ty) => {}
        (DialectKind::Sqlite, FieldType::Date) => return write_date(b, expr),
        (DialectKind::Sqlite, FieldType::Time) => {
            // As a time is stored: no fraction when it is zero.
            b.sql.push_str("replace(strftime('%H:%M:%f', ");
            write_expr(b, expr, None)?;
            b.sql.push_str("), '.000', '')");
            return Ok(());
        }
        _ => {}
    }
    b.sql.push_str("CAST(");
    match (b.d.kind(), ty) {
        _ if null => b.sql.push_str("NULL"),
        (DialectKind::Postgres, FieldType::Date | FieldType::Time) => write_pg_utc_arg(b, expr)?,
        // SQLite cuts a fraction where the others round. Only a real has one,
        // and `round` would cost a large whole number its last digits.
        (DialectKind::Sqlite, t) if is_int(t) && !is.is_some_and(is_int) => {
            b.sql.push_str("CASE typeof(");
            write_expr(b, expr, None)?;
            b.sql.push_str(") WHEN 'real' THEN round(");
            write_expr(b, expr, None)?;
            b.sql.push_str(") ELSE ");
            write_expr(b, expr, None)?;
            b.sql.push_str(" END");
        }
        _ => write_expr(b, expr, None)?,
    }
    b.sql.push_str(" AS ");
    b.sql.push_str(ty_token);
    b.sql.push(')');
    Ok(())
}

/// `DATE(x)`: the day in UTC.
fn write_date(b: &mut Sql<'_>, arg: &Expr) -> Result<(), SqlError> {
    b.sql.push_str("DATE(");
    if b.d.kind() == DialectKind::Postgres {
        write_pg_utc_arg(b, arg)?;
    } else {
        write_expr(b, arg, None)?;
    }
    b.sql.push(')');
    Ok(())
}

/// The type of `expr` when the writer can tell; see
/// [`value_type`](crate::core::value_type::value_type).
fn expr_type(b: &Sql<'_>, expr: &Expr) -> Option<FieldType> {
    value_type::value_type(expr, &|alias, name| find_column(b, alias, name)).map(|t| t.ty)
}

/// The field a column in the current scope reads.
fn find_column(b: &Sql<'_>, alias: Option<&str>, name: &str) -> Option<&'static FieldSchema> {
    match alias {
        Some(alias) => alias_model(b, alias)?.field_by_column(name),
        None if matches!(b.qualifier(), Some(Qualifier::Join(_))) => None,
        None => {
            let depth = b.scope_stack.len();
            let joins = b.joined.iter().filter(move |j| j.depth == depth);
            let joins = joins.filter_map(|j| Some((j.alias, j.target?)));
            crate::core::aggregate_field(b.scope_model()?, joins, name)
        }
    }
}

/// The model `alias` names, innermost query first: its joins, then its
/// table.
fn alias_model(b: &Sql<'_>, alias: &str) -> Option<&'static ModelSchema> {
    (1..=b.scope_stack.len()).rev().find_map(|depth| {
        b.joined
            .iter()
            .rev()
            .find(|j| j.depth == depth && j.alias == alias)
            .and_then(|j| j.target)
            .or_else(|| {
                let s = b.scope_stack[depth - 1];
                (s.name == alias || s.model.table == alias).then_some(s.model)
            })
    })
}

/// True for arithmetic whose operands are both known integers.
fn is_int_expr(b: &Sql<'_>, expr: &Expr) -> bool {
    let int = |e: &Expr| expr_type(b, e).is_some_and(is_int);
    matches!(expr, Expr::BinOp { left, right, .. } if int(left) && int(right))
}

/// Write a PG datetime argument, a timestamptz shifted to UTC so the
/// result ignores the session TimeZone, as MySQL and SQLite do.
fn write_pg_utc_arg(b: &mut Sql<'_>, arg: &Expr) -> Result<(), SqlError> {
    if expr_type(b, arg) != Some(FieldType::DateTime) {
        return write_expr(b, arg, None);
    }
    b.sql.push('(');
    write_expr(b, arg, None)?;
    b.sql.push_str(" AT TIME ZONE 'UTC')");
    Ok(())
}

/// Emit a JSON-path traversal.
///
/// Postgres chains `->` operators, ending in `->>` for [`JsonAs::Text`].
/// Keys are inlined, so an expression index on the same path matches.
///
/// MySQL and SQLite use one `json_extract` call with a path string
/// like `$."k1"."k2"[0]`. Both require a literal there, so the path is
/// inlined. To keep that safe, keys must match `[A-Za-z0-9_]`;
/// anything else returns `OpNotSupportedInDialect`.
///
/// [`JsonAs::Text`]: crate::core::JsonAs::Text
fn write_json_path(
    b: &mut Sql<'_>,
    source: &Expr,
    path: &[JsonPathStep],
    as_: JsonAs,
) -> Result<(), SqlError> {
    let as_text = match as_ {
        JsonAs::Json => false,
        JsonAs::Text => true,
        _ => {
            return Err(SqlError::TypedJsonPath {
                reason: "String, Number and Bool only type a comparison; read with Text or Json",
            })
        }
    };
    let kind = b.d.kind();
    if kind == DialectKind::Postgres {
        check_json_path(path, kind.name())?;
        // Chained `->` … `->>`. PG counts a negative index from the
        // end on its own.
        write_expr(b, source, None)?;
        for (i, step) in path.iter().enumerate() {
            let is_last = i + 1 == path.len();
            let op = if is_last && as_text { " ->> " } else { " -> " };
            b.sql.push_str(op);
            match step {
                // A text literal, so a digit key stays a key. The safe set keeps `'` out.
                JsonPathStep::Key(k) => {
                    b.sql.push('\'');
                    b.sql.push_str(k);
                    b.sql.push('\'');
                }
                JsonPathStep::Index(n) => {
                    // Inline the integer. Bound as a parameter, PG
                    // would type it as text and fail to pick a `->`
                    // overload.
                    b.sql.push_str(&n.to_string());
                }
            }
        }
        return Ok(());
    }
    let json_path = json_path_text(path, kind)?;
    if kind == DialectKind::Mysql {
        if as_text {
            // A JSON null reads as SQL NULL, as PG's `->>` gives.
            b.sql.push_str("JSON_UNQUOTE(NULLIF(JSON_EXTRACT(");
            write_expr(b, source, None)?;
            b.sql.push_str(", '");
            b.sql.push_str(&json_path);
            b.sql.push_str("'), ");
            b.d.write_json_param(&mut b.sql, "'null'");
            b.sql.push_str("))");
        } else {
            b.sql.push_str("JSON_EXTRACT(");
            write_expr(b, source, None)?;
            b.sql.push_str(", '");
            b.sql.push_str(&json_path);
            b.sql.push_str("')");
        }
        return Ok(());
    }
    if as_text {
        // json_extract returns 1/0 for booleans and numbers as numbers;
        // PG's `->>` returns text such as 'true' and '1'.
        b.sql.push_str("CASE json_type(");
        write_expr(b, source, None)?;
        b.sql.push_str(", '");
        b.sql.push_str(&json_path);
        b.sql.push_str(
            "') WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' ELSE CAST(json_extract(",
        );
        write_expr(b, source, None)?;
        b.sql.push_str(", '");
        b.sql.push_str(&json_path);
        b.sql.push_str("') AS TEXT) END");
        return Ok(());
    }
    b.sql.push_str("json_extract(");
    write_expr(b, source, None)?;
    b.sql.push_str(", '");
    b.sql.push_str(&json_path);
    b.sql.push_str("')");
    Ok(())
}

/// Refuse an empty path or an unsafe key: every backend inlines the key.
fn check_json_path(path: &[JsonPathStep], dialect: &'static str) -> Result<(), SqlError> {
    if path.is_empty() {
        return Err(SqlError::OpNotSupportedInDialect {
            op: "JsonPath requires at least one path step",
            dialect,
        });
    }
    for step in path {
        if let JsonPathStep::Key(k) = step {
            if !crate::core::is_safe_json_key(k) {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "JsonPath key contains characters outside the safe set [A-Za-z0-9_]",
                    dialect,
                });
            }
        }
    }
    Ok(())
}

/// `<typed JSON path> <op> <rhs>`. It matches only a value of the path's
/// JSON type and is never NULL, so `NOT` is its exact complement. A
/// missing key and a JSON null match only `IS NULL`. Keys are inlined and
/// the source is written once per use, so bind order follows the text.
fn write_typed_json_compare(
    b: &mut Sql<'_>,
    source: &Expr,
    path: &[JsonPathStep],
    as_: JsonAs,
    op: Op,
    rhs: &Expr,
) -> Result<(), SqlError> {
    check_json_path(path, b.d.name())?;
    let bad = |reason| Err(SqlError::TypedJsonPath { reason });
    let Expr::Literal(v) = rhs else {
        return bad("the right side must be a literal");
    };
    let is_null = match (op, v) {
        (Op::IsNull, SqlValue::Bool(n)) => Some(*n),
        (Op::IsNull, _) => return Err(SqlError::IsNullRequiresBool),
        (Op::Eq, SqlValue::Null) => Some(true),
        (Op::Ne, SqlValue::Null) => Some(false),
        _ => None,
    };
    if let Some(is_null) = is_null {
        return write_json_type_test(b, source, path, None, !is_null);
    }
    let fits = |v: &SqlValue| JsonAs::of_value(v) == Some(as_);
    let values: Vec<&SqlValue> = match v {
        SqlValue::List(items) => items.iter().collect(),
        v => vec![v],
    };
    if !values.iter().all(|v| fits(v)) {
        return bad("the value is not of the path's JSON type");
    }
    let like = matches!(
        op,
        Op::Like | Op::NotLike | Op::LikeEscaped | Op::ILike | Op::NotILike | Op::ILikeEscaped
    );
    let list = matches!(op, Op::In | Op::NotIn);
    match op {
        Op::Eq | Op::Ne if as_ == JsonAs::Bool => {}
        Op::Eq | Op::Ne | Op::Lt | Op::Lte | Op::Gt | Op::Gte if as_ != JsonAs::Bool => {}
        Op::In | Op::NotIn => {}
        _ if like && as_ == JsonAs::String => {}
        _ => return bad("this op does not fit the path's JSON type"),
    }
    if list != matches!(v, SqlValue::List(_)) {
        return Err(SqlError::InRequiresList);
    }
    if list && values.is_empty() {
        write_empty_in(b, op);
        return Ok(());
    }
    let kind = b.d.kind();
    // PG `exact` is containment, which a GIN index on the column serves.
    let keys_only = path.iter().all(|s| matches!(s, JsonPathStep::Key(_)));
    if kind == DialectKind::Postgres && op == Op::Eq && keys_only {
        b.sql.push('(');
        write_expr(b, source, None)?;
        b.sql.push_str(" IS NOT NULL AND ");
        write_expr(b, source, None)?;
        b.sql.push_str(" @> ");
        for step in path {
            if let JsonPathStep::Key(k) = step {
                b.sql.push_str("jsonb_build_object('");
                b.sql.push_str(k);
                b.sql.push_str("', ");
            }
        }
        write_pg_jsonb_value(b, as_, v.clone())?;
        for _ in path {
            b.sql.push(')');
        }
        b.sql.push(')');
        return Ok(());
    }
    b.sql.push('(');
    write_json_type_test(b, source, path, Some(as_), false)?;
    b.sql.push_str(" AND ");
    // MySQL does not support `IN` on JSON values: chain `=` / `<>`.
    if list && kind == DialectKind::Mysql {
        let (cmp, join) = if op == Op::In {
            (" = ", " OR ")
        } else {
            (" <> ", " AND ")
        };
        b.sql.push('(');
        for (i, v) in values.into_iter().enumerate() {
            if i > 0 {
                b.sql.push_str(join);
            }
            write_typed_json_operand(b, source, path, as_)?;
            b.sql.push_str(cmp);
            write_typed_json_value(b, as_, v.clone())?;
        }
        b.sql.push_str("))");
        return Ok(());
    }
    let start = b.sql.len();
    write_typed_json_operand(b, source, path, as_)?;
    if like {
        let lhs = b.sql.split_off(start);
        let SqlValue::String(_) = v else {
            return bad("a LIKE pattern must be a string");
        };
        if matches!(op, Op::ILike | Op::NotILike | Op::ILikeEscaped) {
            let p = b.bind(v.clone());
            b.d.write_ilike_typed(&mut b.sql, &lhs, None, &p, op == Op::NotILike);
            if op == Op::ILikeEscaped {
                b.sql.push_str(LIKE_ESCAPE_CLAUSE);
            }
        } else {
            write_like(
                b,
                &lhs,
                None,
                v.clone(),
                op == Op::NotLike,
                op == Op::LikeEscaped,
            );
        }
        b.sql.push(')');
        return Ok(());
    }
    b.sql.push_str(match op {
        Op::Eq => " = ",
        Op::Ne => " <> ",
        Op::Lt => " < ",
        Op::Lte => " <= ",
        Op::Gt => " > ",
        Op::Gte => " >= ",
        Op::In => " IN (",
        _ => " NOT IN (",
    });
    for (i, v) in values.into_iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        write_typed_json_value(b, as_, v.clone())?;
    }
    if list {
        b.sql.push(')');
    }
    b.sql.push(')');
    Ok(())
}

/// `<JSON type of the path> [NOT] IN (<names>)`, never NULL: a missing key,
/// a SQL NULL column and (SQLite) invalid JSON read as JSON null. `None`
/// tests for null.
fn write_json_type_test(
    b: &mut Sql<'_>,
    source: &Expr,
    path: &[JsonPathStep],
    as_: Option<JsonAs>,
    negated: bool,
) -> Result<(), SqlError> {
    let kind = b.d.kind();
    let names: &[&str] = match (kind, as_) {
        (DialectKind::Postgres, None) => &["null"],
        (DialectKind::Postgres, Some(JsonAs::Number)) => &["number"],
        (DialectKind::Postgres, Some(JsonAs::String)) => &["string"],
        (DialectKind::Postgres, Some(_)) => &["boolean"],
        (DialectKind::Mysql, None) => &["NULL"],
        // MariaDB reports only INTEGER and DOUBLE.
        (DialectKind::Mysql, Some(JsonAs::Number)) => {
            &["INTEGER", "UNSIGNED INTEGER", "DECIMAL", "DOUBLE"]
        }
        (DialectKind::Mysql, Some(JsonAs::String)) => &["STRING"],
        (DialectKind::Mysql, Some(_)) => &["BOOLEAN"],
        (_, None) => &["null"],
        (_, Some(JsonAs::Number)) => &["integer", "real"],
        (_, Some(JsonAs::String)) => &["text"],
        (_, Some(_)) => &["true", "false"],
    };
    b.sql.push_str("COALESCE(");
    match kind {
        DialectKind::Postgres => {
            b.sql.push_str("jsonb_typeof(");
            write_json_path(b, source, path, JsonAs::Json)?;
            b.sql.push(')');
        }
        DialectKind::Mysql => {
            b.sql.push_str("JSON_TYPE(");
            write_json_path(b, source, path, JsonAs::Json)?;
            b.sql.push(')');
        }
        _ => {
            // `json_type` raises on invalid JSON; CASE is evaluated lazily.
            let p = json_path_text(path, kind)?;
            b.sql.push_str("CASE WHEN json_valid(");
            write_expr(b, source, None)?;
            b.sql.push_str(") THEN json_type(");
            write_expr(b, source, None)?;
            b.sql.push_str(", '");
            b.sql.push_str(&p);
            b.sql.push_str("') END");
        }
    }
    b.sql.push_str(if kind == DialectKind::Mysql {
        ", 'NULL')"
    } else {
        ", 'null')"
    });
    b.sql.push_str(if negated { " NOT IN (" } else { " IN (" });
    for (i, n) in names.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        b.sql.push('\'');
        b.sql.push_str(n);
        b.sql.push('\'');
    }
    b.sql.push(')');
    Ok(())
}

/// The left side of a typed comparison. MySQL compares the JSON value
/// itself (exact for integers); MariaDB's JSON is text, so it reads a DECIMAL.
fn write_typed_json_operand(
    b: &mut Sql<'_>,
    source: &Expr,
    path: &[JsonPathStep],
    as_: JsonAs,
) -> Result<(), SqlError> {
    let kind = b.d.kind();
    match kind {
        DialectKind::Postgres => {
            let read = if as_ == JsonAs::String {
                JsonAs::Text
            } else {
                JsonAs::Json
            };
            write_json_path(b, source, path, read)
        }
        DialectKind::Mysql => {
            let p = json_path_text(path, kind)?;
            let (open, close) = match as_ {
                JsonAs::String => ("JSON_UNQUOTE(JSON_EXTRACT(", "))"),
                JsonAs::Number => ("", ""),
                _ => ("JSON_EXTRACT(", ")"),
            };
            if as_ == JsonAs::Number {
                ByServer {
                    mysql: "JSON_EXTRACT(",
                    mariadb: "CAST(JSON_VALUE(",
                }
                .write(&mut b.sql);
            }
            b.sql.push_str(open);
            write_expr(b, source, None)?;
            b.sql.push_str(", '");
            b.sql.push_str(&p);
            b.sql.push('\'');
            b.sql.push_str(close);
            if as_ == JsonAs::Number {
                b.sql.push(')');
                ByServer {
                    mysql: "",
                    mariadb: "AS DECIMAL(65,30))",
                }
                .write(&mut b.sql);
            }
            Ok(())
        }
        // `json_extract` raises on invalid JSON and AND does not short-circuit.
        _ => {
            b.sql.push_str("CASE WHEN json_valid(");
            write_expr(b, source, None)?;
            b.sql.push_str(") THEN ");
            write_json_path(b, source, path, JsonAs::Json)?;
            b.sql.push_str(" END");
            Ok(())
        }
    }
}

/// One bound value on the right of a typed comparison.
fn write_typed_json_value(b: &mut Sql<'_>, as_: JsonAs, v: SqlValue) -> Result<(), SqlError> {
    match (b.d.kind(), as_) {
        (DialectKind::Postgres, JsonAs::Number | JsonAs::Bool) => write_pg_jsonb_value(b, as_, v)?,
        (DialectKind::Mysql, JsonAs::Number) => {
            b.sql.push_str("CAST(");
            let text = number_text(v)?;
            check_decimal_65_30(&text)?;
            b.write_bind(text);
            b.sql.push_str(" AS DECIMAL(65,30))");
        }
        // JSON_UNQUOTE gives utf8mb4_bin; a `_ci` bind would make `=` case-blind.
        (DialectKind::Mysql, JsonAs::String) => {
            b.write_bind(v);
            b.sql.push_str(" COLLATE utf8mb4_bin");
        }
        // MySQL compares JSON `true` with a JSON value; MariaDB with the text.
        (DialectKind::Mysql, JsonAs::Bool) => {
            let v = match v {
                SqlValue::Bool(t) => SqlValue::Json(Value::Bool(t)),
                v => v,
            };
            b.write_bind(v);
        }
        _ => b.write_bind(v),
    }
    Ok(())
}

/// A number bound as its exact decimal text. One bind type for every number
/// keeps a cached prepared statement from re-reading an `i64` as a double.
fn number_text(v: SqlValue) -> Result<SqlValue, SqlError> {
    let text = match v {
        SqlValue::I16(n) => n.to_string(),
        SqlValue::I32(n) => n.to_string(),
        SqlValue::I64(n) => n.to_string(),
        SqlValue::Decimal(d) => d.to_string(),
        SqlValue::F32(f) if f.is_finite() => f.to_string(),
        SqlValue::F64(f) if f.is_finite() => f.to_string(),
        _ => {
            return Err(SqlError::TypedJsonPath {
                reason: "a JSON number must be finite",
            })
        }
    };
    Ok(SqlValue::String(text))
}

/// Refuse a number `DECIMAL(65,30)` would round or saturate, which would
/// match the wrong rows silently.
fn check_decimal_65_30(text: &SqlValue) -> Result<(), SqlError> {
    let SqlValue::String(t) = text else {
        return Ok(());
    };
    let t = t.trim_start_matches('-');
    let (int, frac) = t.split_once('.').unwrap_or((t, ""));
    if int.trim_start_matches('0').len() > 35 || frac.len() > 30 {
        return Err(SqlError::TypedJsonPath {
            reason: "a number needs at most 35 integer and 30 fractional digits on MySQL",
        });
    }
    Ok(())
}

/// `to_jsonb(CAST(<bind> AS <type>))`, so `jsonb` compares by JSON value.
fn write_pg_jsonb_value(b: &mut Sql<'_>, as_: JsonAs, v: SqlValue) -> Result<(), SqlError> {
    let v = if as_ == JsonAs::Number {
        number_text(v)?
    } else {
        v
    };
    b.sql.push_str("to_jsonb(CAST(");
    b.write_bind(v);
    b.sql.push_str(match as_ {
        JsonAs::Number => " AS numeric))",
        JsonAs::Bool => " AS boolean))",
        _ => " AS text))",
    });
    Ok(())
}

/// The checked MySQL `$."<k>"[<n>]` / SQLite `$.<k>[<n>]` path string.
fn json_path_text(path: &[JsonPathStep], kind: DialectKind) -> Result<String, SqlError> {
    let dialect = kind.name();
    check_json_path(path, dialect)?;
    let mut json_path = String::from("$");
    for step in path {
        match step {
            // MySQL rejects a bare `$.2fa`; SQLite takes it. The safe set keeps `"` out.
            JsonPathStep::Key(k) if kind == DialectKind::Mysql => {
                json_path.push_str(".\"");
                json_path.push_str(k);
                json_path.push('"');
            }
            JsonPathStep::Key(k) => {
                json_path.push('.');
                json_path.push_str(k);
            }
            JsonPathStep::Index(n) => {
                if *n < 0 {
                    // SQLite 3.31+ counts from the end with `$[#-1]`.
                    // MySQL's path grammar has no negative form.
                    if kind == DialectKind::Sqlite {
                        json_path.push_str("[#");
                        json_path.push_str(&n.to_string());
                        json_path.push(']');
                    } else {
                        return Err(SqlError::OpNotSupportedInDialect {
                            op: "JsonPath negative indices are unsupported on MySQL (the $[N] path grammar has no negative form; PG + SQLite support them)",
                            dialect,
                        });
                    }
                } else {
                    json_path.push('[');
                    json_path.push_str(&n.to_string());
                    json_path.push(']');
                }
            }
        }
    }
    Ok(json_path)
}

/// A SQLite JSON path as JSON text: `json_extract` would turn `"a"` into
/// `a` and `true` into `1`. Invalid JSON reads as a missing key. Whether
/// `lhs` was one.
fn write_sqlite_json_node(b: &mut Sql<'_>, lhs: &Expr) -> Result<bool, SqlError> {
    let (
        DialectKind::Sqlite,
        Expr::JsonPath {
            source,
            path,
            as_: JsonAs::Json,
        },
    ) = (b.d.kind(), lhs)
    else {
        return Ok(false);
    };
    let p = json_path_text(path, DialectKind::Sqlite)?;
    b.sql.push_str("CASE WHEN json_valid(");
    write_expr(b, source, None)?;
    b.sql.push_str(") THEN ");
    write_expr(b, source, None)?;
    b.sql.push_str(&format!(" -> '{p}' END"));
    Ok(true)
}

/// SQLite `json_path = <JSON null, object or array>` by value, as PG's
/// `jsonb` compares: `json_extract` gives NULL for a JSON null and the
/// stored text for an object, key order included. `Ok(false)`
/// when the comparison is not one of those.
fn write_sqlite_json_value_eq(
    b: &mut Sql<'_>,
    lhs: &Expr,
    op: Op,
    rhs: &Expr,
) -> Result<bool, SqlError> {
    let (
        Expr::JsonPath {
            source,
            path,
            as_: JsonAs::Json,
        },
        Expr::Literal(SqlValue::Json(v)),
        Op::Eq | Op::Ne,
        DialectKind::Sqlite,
    ) = (lhs, rhs, op, b.d.kind())
    else {
        return Ok(false);
    };
    if !(v.is_null() || v.is_object() || v.is_array()) {
        return Ok(false);
    }
    let p = json_path_text(path, DialectKind::Sqlite)?;
    let ne = matches!(op, Op::Ne);
    if !v.is_null() {
        b.sql.push('(');
    }
    b.sql.push_str("json_type(");
    write_expr(b, source, None)?;
    if v.is_null() {
        b.sql.push_str(&format!(", '{p}') "));
        b.sql.push_str(if ne { "<> 'null'" } else { "= 'null'" });
        return Ok(true);
    }
    // Same (relative key, type, atom) rows both ways; arrays keep order.
    // integer and real are one type, so 1 = 1.0 as on PG and MySQL.
    let ty = "CASE WHEN type IN ('integer', 'real') THEN 'number' ELSE type END";
    // Cut at the root row's fullkey: SQLite < 3.45 rewrites it, so `p` can differ.
    let col = format!(
        "SELECT substr(fullkey, min(length(fullkey)) OVER () + 1), {ty}, atom FROM json_tree("
    );
    let lit = format!("SELECT substr(fullkey, 2), {ty}, atom FROM json_tree(");
    b.sql.push_str(&format!(", '{p}') IS NOT NULL AND "));
    b.sql.push_str(if ne { "NOT (" } else { "(" });
    b.sql.push_str("NOT EXISTS (");
    b.sql.push_str(&col);
    write_expr(b, source, None)?;
    b.sql.push_str(&format!(", '{p}') EXCEPT {lit}"));
    b.push_param(SqlValue::Json(v.clone()));
    b.sql.push_str(&format!(")) AND NOT EXISTS ({lit}"));
    b.push_param(SqlValue::Json(v.clone()));
    b.sql.push_str(&format!(") EXCEPT {col}"));
    write_expr(b, source, None)?;
    b.sql.push_str(&format!(", '{p}'))))"));
    Ok(true)
}

/// Emit `<fn>(args) OVER (PARTITION BY … ORDER BY … [frame])`. This
/// is standard SQL, accepted as-is by PG 9.0+, MySQL 8.0+ and
/// SQLite 3.25+.
fn write_window_expr(b: &mut Sql<'_>, w: &WindowExpr) -> Result<(), SqlError> {
    let start = b.sql.len();
    let p0 = b.params.len();
    write_window_call(b, w)?;
    // The same value kind as the plain total.
    let total = match w.kind {
        WindowFn::Sum => Some(AggFunc::Sum),
        WindowFn::Avg => Some(AggFunc::Avg),
        _ => None,
    };
    if let Some(kind) = total.and_then(|f| aggregate_cast_kind(b, f, w.args.first())) {
        let written = b.sql.split_off(start);
        b.sql.push_str(&apply_agg_cast(b.d, kind, &written));
    }
    if b.d.kind() == DialectKind::Mysql {
        write_mariadb_lag_default(b, w, start, p0)?;
    }
    Ok(())
}

/// MariaDB's LAG / LEAD take no default, so its arm picks the default by
/// row position. Only when the default holds the call's one bind: both
/// arms must bind the same values in the same order.
fn write_mariadb_lag_default(
    b: &mut Sql<'_>,
    w: &WindowExpr,
    start: usize,
    p0: usize,
) -> Result<(), SqlError> {
    let (Some(x), Some(Expr::Literal(SqlValue::I64(n))), Some(d), 3) =
        (w.args.first(), w.args.get(1), w.args.get(2), w.args.len())
    else {
        return Ok(());
    };
    if !matches!(w.kind, WindowFn::Lag | WindowFn::Lead) || *n < 0 {
        return Ok(());
    }
    let call_params = b.params.len() - p0;
    let piece = |b: &mut Sql<'_>, write: &dyn Fn(&mut Sql<'_>) -> Result<(), SqlError>| {
        let (at, pm) = (b.sql.len(), b.params.len());
        write(b)?;
        let text = b.sql[at..].to_owned();
        let binds = b.params.len() - pm;
        b.sql.truncate(at);
        b.params.truncate(pm);
        Ok::<_, SqlError>((text, binds))
    };
    let (x, x_binds) = piece(b, &|b| write_expr(b, x, None))?;
    let (d, d_binds) = piece(b, &|b| write_expr(b, d, None))?;
    let (spec, _) = piece(b, &|b| {
        write_window_spec(b, w, true, false);
        Ok(())
    })?;
    let (part, _) = piece(b, &|b| {
        write_window_spec(b, w, false, false);
        Ok(())
    })?;
    if x_binds != 0 || d_binds != call_params {
        return Ok(());
    }
    // A JSON default carries its own per-server comments: read each arm
    // as its server would, so neither arm holds a `*/`.
    use super::mysql::resolve_by_server as resolve;
    let my = resolve(&b.sql[start..], false);
    let maria = [&x, &d, &spec, &part].map(|t| resolve(t, true));
    let (Some(mysql), [Some(x), Some(d), Some(spec), Some(part)]) = (my, maria) else {
        return Ok(());
    };
    let maria = match w.kind {
        WindowFn::Lag => format!(
            "(CASE WHEN ROW_NUMBER() OVER ({spec}) > {n} \
             THEN LAG({x}, {n}) OVER ({spec}) ELSE {d} END)"
        ),
        _ => format!(
            "(CASE WHEN COUNT(*) OVER ({part}) - ROW_NUMBER() OVER ({spec}) >= {n} \
             THEN LEAD({x}, {n}) OVER ({spec}) ELSE {d} END)"
        ),
    };
    b.sql.truncate(start);
    ByServer {
        mysql: &mysql,
        mariadb: &maria,
    }
    .write(&mut b.sql);
    Ok(())
}

fn write_window_call(b: &mut Sql<'_>, w: &WindowExpr) -> Result<(), SqlError> {
    let fn_name = match w.kind {
        WindowFn::RowNumber => "ROW_NUMBER",
        WindowFn::Rank => "RANK",
        WindowFn::DenseRank => "DENSE_RANK",
        WindowFn::Ntile => "NTILE",
        WindowFn::Lag => "LAG",
        WindowFn::Lead => "LEAD",
        WindowFn::FirstValue => "FIRST_VALUE",
        WindowFn::LastValue => "LAST_VALUE",
        WindowFn::Sum => "SUM",
        WindowFn::Avg => "AVG",
        WindowFn::Min => "MIN",
        WindowFn::Max => "MAX",
        WindowFn::Count => "COUNT",
    };
    b.sql.push_str(fn_name);
    b.sql.push('(');
    // `COUNT()` is not valid SQL, so a bare `count_over()` means
    // the windowed `COUNT(*)`.
    if matches!(w.kind, WindowFn::Count) && w.args.is_empty() {
        b.sql.push('*');
    }
    // PG's LAG, LEAD and NTILE want their offset or bucket count as
    // `integer`. A bound `i64` arrives as `bigint` and the function
    // lookup fails, so write that one argument inline. The other
    // arguments bind normally.
    let integer_arg_index: Option<usize> = match w.kind {
        WindowFn::Lag | WindowFn::Lead => Some(1),
        WindowFn::Ntile => Some(0),
        _ => None,
    };
    for (i, arg) in w.args.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        if integer_arg_index == Some(i) {
            if let Expr::Literal(SqlValue::I64(n)) = arg {
                use std::fmt::Write as _;
                let _ = write!(b.sql, "{n}");
                continue;
            }
        }
        write_expr(b, arg, None)?;
    }
    b.sql.push_str(") OVER (");
    write_window_spec(b, w, true, true);
    b.sql.push(')');
    Ok(())
}

/// `PARTITION BY … [ORDER BY …] [frame]`, the inside of `OVER (…)`.
fn write_window_spec(b: &mut Sql<'_>, w: &WindowExpr, order: bool, frame: bool) {
    let mut first_clause = true;
    if !w.partition_by.is_empty() {
        b.sql.push_str("PARTITION BY ");
        for (i, col) in w.partition_by.iter().enumerate() {
            if i > 0 {
                b.sql.push_str(", ");
            }
            // Qualified like the window's args, or a join makes it ambiguous.
            b.write_scope_col(col);
        }
        first_clause = false;
    }
    if order && !w.order_by.is_empty() {
        if !first_clause {
            b.sql.push(' ');
        }
        b.sql.push_str("ORDER BY ");
        for (i, o) in w.order_by.iter().enumerate() {
            if i > 0 {
                b.sql.push_str(", ");
            }
            b.write_scope_col(o.column);
            if o.desc {
                b.sql.push_str(" DESC");
            }
        }
        first_clause = false;
    }
    if let Some(f) = w.frame.as_ref().filter(|_| frame) {
        if !first_clause {
            b.sql.push(' ');
        }
        write_window_frame(b, f);
    }
}

fn write_window_frame(b: &mut Sql<'_>, frame: &crate::core::WindowFrame) {
    use crate::core::{FrameBoundary, FrameKind};
    b.sql.push_str(match frame.kind {
        FrameKind::Rows => "ROWS",
        FrameKind::Range => "RANGE",
    });
    b.sql.push(' ');
    if frame.end.is_some() {
        b.sql.push_str("BETWEEN ");
    }
    write_frame_boundary(b, frame.start);
    if let Some(end) = frame.end {
        b.sql.push_str(" AND ");
        write_frame_boundary(b, end);
    }

    fn write_frame_boundary(b: &mut Sql<'_>, bound: FrameBoundary) {
        match bound {
            FrameBoundary::UnboundedPreceding => b.sql.push_str("UNBOUNDED PRECEDING"),
            FrameBoundary::Preceding(n) => {
                use std::fmt::Write as _;
                let _ = write!(b.sql, "{n} PRECEDING");
            }
            FrameBoundary::CurrentRow => b.sql.push_str("CURRENT ROW"),
            FrameBoundary::Following(n) => {
                use std::fmt::Write as _;
                let _ = write!(b.sql, "{n} FOLLOWING");
            }
            FrameBoundary::UnboundedFollowing => b.sql.push_str("UNBOUNDED FOLLOWING"),
        }
    }
}

/// Emit `CASE WHEN c1 THEN t1 [WHEN c2 THEN t2 …] [ELSE d] END`.
/// Standard SQL-92, identical across PG / MySQL / SQLite — no
/// dialect dispatch needed.
///
/// Rejects empty `branches` at emit time: a `CASE` with no `WHEN`
/// clauses is a parse error on every backend, so surfacing it as
/// `SqlError::EmptyCaseBranches` at compile gives a clearer message
/// than letting the database complain.
///
/// `cast` is the one of the column the result goes to.
fn write_case(
    b: &mut Sql<'_>,
    branches: &[CaseBranch],
    default: Option<&Expr>,
    cast: Option<BindCast>,
) -> Result<(), SqlError> {
    if branches.is_empty() {
        return Err(SqlError::EmptyCaseBranches);
    }
    b.sql.push_str("CASE");
    for branch in branches {
        // An empty `And` means "no filter" at the top of an UPDATE,
        // but here it would leave a hole in `WHEN … THEN`.
        if branch.condition.is_empty() {
            return Err(SqlError::EmptyCaseWhenCondition);
        }
        b.sql.push_str(" WHEN ");
        write_where_expr(b, &branch.condition, b.column_model())?;
        b.sql.push_str(" THEN ");
        write_expr(b, &branch.then, cast)?;
    }
    if let Some(d) = default {
        b.sql.push_str(" ELSE ");
        write_expr(b, d, cast)?;
    }
    b.sql.push_str(" END");
    Ok(())
}

/// Emit a scalar function call. Most are a plain `FN(args…)` on
/// every dialect; the ones that differ get their own arm.
#[allow(clippy::too_many_lines)] // Per-fn arms are inherently linear.
fn write_function(b: &mut Sql<'_>, kind: ScalarFn, args: &[Expr]) -> Result<(), SqlError> {
    use crate::core::ScalarFn as F;
    match kind {
        // -------- text: simple FN(arg) — unary, arity-checked --------
        F::Lower => write_call_unary(b, "LOWER", args),
        F::Upper => write_call_unary(b, "UPPER", args),
        // MySQL's own `LENGTH` counts bytes.
        F::Length if b.d.kind() == DialectKind::Mysql => write_call_unary(b, "CHAR_LENGTH", args),
        F::Length => write_call_unary(b, "LENGTH", args),
        F::Trim => write_call_unary(b, "TRIM", args),
        F::LTrim => write_call_unary(b, "LTRIM", args),
        F::RTrim => write_call_unary(b, "RTRIM", args),

        // -------- text: 3-ary FN(s, from, to) --------
        F::Replace => {
            if args.len() != 3 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "REPLACE",
                    expected: "3",
                    got: args.len(),
                });
            }
            write_call(b, "REPLACE", args)
        }

        // -------- CONCAT: PG/MySQL native, SQLite `||` --------
        F::Concat => {
            if args.is_empty() {
                return Err(SqlError::FunctionArityMismatch {
                    func: "CONCAT",
                    expected: ">= 1",
                    got: 0,
                });
            }
            if b.d.kind() == DialectKind::Mysql {
                return write_call(b, "CONCAT", args);
            }
            // A `||` chain, in parens to keep precedence clear. PG's
            // CONCAT skips NULLs; `||` returns NULL, as MySQL's CONCAT.
            let pg = b.d.kind() == DialectKind::Postgres;
            b.sql.push('(');
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    b.sql.push_str(" || ");
                }
                if pg {
                    b.sql.push_str("CAST(");
                }
                write_expr(b, a, None)?;
                if pg {
                    b.sql.push_str(" AS TEXT)");
                }
            }
            b.sql.push(')');
            Ok(())
        }

        // -------- SUBSTR: PG uses `FROM…FOR…`, MySQL/SQLite use commas --------
        F::Substr => {
            if args.len() != 3 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "SUBSTRING",
                    expected: "3",
                    got: args.len(),
                });
            }
            if b.d.kind() == DialectKind::Postgres {
                b.sql.push_str("SUBSTRING(");
                write_expr(b, &args[0], None)?;
                b.sql.push_str(" FROM ");
                write_int_arg(b, &args[1])?;
                b.sql.push_str(" FOR ");
                write_int_arg(b, &args[2])?;
                b.sql.push(')');
                Ok(())
            } else {
                // MySQL spells it SUBSTRING; SQLite spells it substr.
                // Both accept the comma form.
                let name = if b.d.kind() == DialectKind::Mysql {
                    "SUBSTRING"
                } else {
                    "SUBSTR"
                };
                write_call(b, name, args)
            }
        }

        // -------- math: simple unary, arity-checked --------
        F::Abs => write_call_unary(b, "ABS", args),
        F::Floor if b.d.kind() == DialectKind::Sqlite => write_sqlite_whole(b, " - ", " > ", args),
        F::Ceil if b.d.kind() == DialectKind::Sqlite => write_sqlite_whole(b, " + ", " < ", args),
        F::Floor => write_call_unary(b, "FLOOR", args),
        F::Ceil => write_call_unary(b, "CEIL", args),
        F::Round => {
            // Takes 1 or 2 arguments, spelled the same everywhere.
            if args.is_empty() || args.len() > 2 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "ROUND",
                    expected: "1 or 2",
                    got: args.len(),
                });
            }
            // SQLite reads negative places as 0, so scale by hand.
            if let (DialectKind::Sqlite, Some(n @ ..=-1)) =
                (b.d.kind(), args.get(1).and_then(int_literal))
            {
                // A power past what a float holds rounds to 0 all the same.
                let power = n.unsigned_abs().min(300);
                b.sql.push_str("(ROUND(");
                write_expr(b, &args[0], None)?;
                let _ = write!(b.sql, " / 1e{power}) * 1e{power})");
                return Ok(());
            }
            // PG has only `round(numeric, int)`: a float goes through
            // NUMERIC and back, so the row still decodes as a float.
            let float = match expr_type(b, &args[0]) {
                Some(FieldType::F64) => Some("DOUBLE PRECISION"),
                Some(FieldType::F32) => Some("REAL"),
                _ => None,
            };
            match float {
                Some(ty) if args.len() == 2 && b.d.kind() == DialectKind::Postgres => {
                    b.sql.push_str("CAST(ROUND(CAST(");
                    write_expr(b, &args[0], None)?;
                    b.sql.push_str(" AS NUMERIC), ");
                    write_int_arg(b, &args[1])?;
                    b.sql.push_str(") AS ");
                    b.sql.push_str(ty);
                    b.sql.push(')');
                    Ok(())
                }
                _ => write_call_ints(b, "ROUND", args, &[1]),
            }
        }

        // -------- comparison / NULL --------
        F::Coalesce => {
            if args.is_empty() {
                return Err(SqlError::FunctionArityMismatch {
                    func: "COALESCE",
                    expected: ">= 1",
                    got: 0,
                });
            }
            write_call(b, "COALESCE", args)
        }
        F::Greatest => {
            if args.is_empty() {
                return Err(SqlError::FunctionArityMismatch {
                    func: "GREATEST",
                    expected: ">= 1",
                    got: 0,
                });
            }
            // SQLite has no GREATEST; its scalar `MAX(a, b, …)` needs
            // two or more arguments. With one, SQLite reads `MAX(x)`
            // as the aggregate, which means something else entirely.
            if b.d.kind() == DialectKind::Sqlite && args.len() == 1 {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "GREATEST with 1 argument (SQLite collides with the aggregate MAX)",
                    dialect: "sqlite",
                });
            }
            let name = if b.d.kind() == DialectKind::Sqlite {
                "MAX"
            } else {
                "GREATEST"
            };
            write_call(b, name, args)
        }
        F::Least => {
            if args.is_empty() {
                return Err(SqlError::FunctionArityMismatch {
                    func: "LEAST",
                    expected: ">= 1",
                    got: 0,
                });
            }
            // Same one-argument problem as `Greatest` above.
            if b.d.kind() == DialectKind::Sqlite && args.len() == 1 {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "LEAST with 1 argument (SQLite collides with the aggregate MIN)",
                    dialect: "sqlite",
                });
            }
            let name = if b.d.kind() == DialectKind::Sqlite {
                "MIN"
            } else {
                "LEAST"
            };
            write_call(b, name, args)
        }
        F::NullIf => {
            if args.len() != 2 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "NULLIF",
                    expected: "2",
                    got: args.len(),
                });
            }
            write_call(b, "NULLIF", args)
        }
        F::DecimalDiv => write_decimal_div(b, args),

        // -------- date/time --------
        F::Now => {
            if !args.is_empty() {
                return Err(SqlError::FunctionArityMismatch {
                    func: "NOW",
                    expected: "0",
                    got: args.len(),
                });
            }
            // A UTC instant comparable with bound datetimes: MySQL's `NOW()`
            // follows the session time zone, SQLite's text must match the bind shape.
            b.sql.push_str(&b.d.utc_now_sql());
            Ok(())
        }
        F::NowPlusSecs => {
            let [secs] = args else {
                return Err(SqlError::FunctionArityMismatch {
                    func: "NOW_PLUS_SECS",
                    expected: "1",
                    got: args.len(),
                });
            };
            let start = b.sql.len();
            write_expr(b, secs, None)?;
            let secs = b.sql.split_off(start);
            b.sql.push_str(&b.d.utc_now_plus_secs_sql(&secs));
            Ok(())
        }
        F::ExtractYear => write_extract_int(b, ExtractField::Year, args),
        F::ExtractMonth => write_extract_int(b, ExtractField::Month, args),
        F::ExtractDay => write_extract_int(b, ExtractField::Day, args),
        F::ExtractHour => write_extract_int(b, ExtractField::Hour, args),
        F::ExtractMinute => write_extract_int(b, ExtractField::Minute, args),
        F::ExtractSecond => write_extract_int(b, ExtractField::Second, args),
        F::ExtractWeek => write_extract_int(b, ExtractField::Week, args),
        F::ExtractWeekDay => write_extract_weekday(b, args),
        F::ExtractQuarter => {
            if args.len() != 1 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "EXTRACT(QUARTER)",
                    expected: "1",
                    got: args.len(),
                });
            }
            write_extract_int(b, ExtractField::Quarter, args)
        }
        F::TruncDate => {
            if args.len() != 1 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "DATE",
                    expected: "1",
                    got: args.len(),
                });
            }
            write_date(b, &args[0])
        }
        F::DateBucket { unit, zone } => write_date_bucket(b, unit, zone, args),
        F::JsonArrayLength => {
            if args.len() != 1 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "JSON_ARRAY_LENGTH",
                    expected: "1",
                    got: args.len(),
                });
            }
            let fname = match b.d.kind() {
                DialectKind::Postgres => "jsonb_array_length",
                DialectKind::Mysql => "JSON_LENGTH",
                // SQLite 3.38+.
                DialectKind::Sqlite => "json_array_length",
            };
            b.sql.push_str(fname);
            b.sql.push('(');
            write_expr(b, &args[0], None)?;
            b.sql.push(')');
            Ok(())
        }

        // -------- pg_trgm: PG-only, arity 2 --------
        F::TrigramSimilarity | F::TrigramWordSimilarity => {
            let fname = if matches!(kind, F::TrigramWordSimilarity) {
                "WORD_SIMILARITY"
            } else {
                "SIMILARITY"
            };
            if args.len() != 2 {
                return Err(SqlError::FunctionArityMismatch {
                    func: if matches!(kind, F::TrigramWordSimilarity) {
                        "WORD_SIMILARITY"
                    } else {
                        "SIMILARITY"
                    },
                    expected: "2",
                    got: args.len(),
                });
            }
            if b.d.kind() != DialectKind::Postgres {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: if matches!(kind, F::TrigramWordSimilarity) {
                        "WORD_SIMILARITY (pg_trgm) is Postgres-only"
                    } else {
                        "SIMILARITY (pg_trgm) is Postgres-only"
                    },
                    dialect: b.d.name(),
                });
            }
            b.sql.push_str(fname);
            b.sql.push('(');
            write_expr(b, &args[0], None)?;
            b.sql.push_str(", ");
            write_expr(b, &args[1], None)?;
            b.sql.push(')');
            Ok(())
        }

        // -------- Postgres FTS: PG-only --------
        F::ToTsVector | F::PlainToTsQuery => {
            let fname = if matches!(kind, F::ToTsVector) {
                "to_tsvector"
            } else {
                "plainto_tsquery"
            };
            if args.len() != 1 {
                return Err(SqlError::FunctionArityMismatch {
                    func: if matches!(kind, F::ToTsVector) {
                        "to_tsvector"
                    } else {
                        "plainto_tsquery"
                    },
                    expected: "1",
                    got: args.len(),
                });
            }
            if b.d.kind() != DialectKind::Postgres {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: if matches!(kind, F::ToTsVector) {
                        "to_tsvector (FTS) is Postgres-only"
                    } else {
                        "plainto_tsquery (FTS) is Postgres-only"
                    },
                    dialect: b.d.name(),
                });
            }
            b.sql.push_str(fname);
            b.sql.push('(');
            write_expr(b, &args[0], None)?;
            b.sql.push(')');
            Ok(())
        }
        F::TsRank => {
            if args.len() != 2 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "ts_rank",
                    expected: "2",
                    got: args.len(),
                });
            }
            if b.d.kind() != DialectKind::Postgres {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "ts_rank (FTS) is Postgres-only",
                    dialect: b.d.name(),
                });
            }
            b.sql.push_str("ts_rank(");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(", ");
            write_expr(b, &args[1], None)?;
            b.sql.push(')');
            Ok(())
        }
        F::TsHeadline => {
            if args.len() != 2 && args.len() != 3 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "ts_headline",
                    expected: "2 or 3",
                    got: args.len(),
                });
            }
            if b.d.kind() != DialectKind::Postgres {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "ts_headline (FTS) is Postgres-only",
                    dialect: b.d.name(),
                });
            }
            b.sql.push_str("ts_headline(");
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    b.sql.push_str(", ");
                }
                write_expr(b, a, None)?;
            }
            b.sql.push(')');
            Ok(())
        }
        F::PhraseToTsQuery | F::WebsearchToTsQuery | F::ToTsQuery => {
            let fname = match kind {
                F::PhraseToTsQuery => "phraseto_tsquery",
                F::WebsearchToTsQuery => "websearch_to_tsquery",
                F::ToTsQuery => "to_tsquery",
                _ => unreachable!(),
            };
            if args.len() != 1 {
                return Err(SqlError::FunctionArityMismatch {
                    func: fname,
                    expected: "1",
                    got: args.len(),
                });
            }
            if b.d.kind() != DialectKind::Postgres {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: match kind {
                        F::PhraseToTsQuery => "phraseto_tsquery (FTS) is Postgres-only",
                        F::WebsearchToTsQuery => "websearch_to_tsquery (FTS) is Postgres-only",
                        F::ToTsQuery => "to_tsquery (FTS) is Postgres-only",
                        _ => unreachable!(),
                    },
                    dialect: b.d.name(),
                });
            }
            b.sql.push_str(fname);
            b.sql.push('(');
            write_expr(b, &args[0], None)?;
            b.sql.push(')');
            Ok(())
        }
        F::TsRankCd => {
            if args.len() != 2 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "ts_rank_cd",
                    expected: "2",
                    got: args.len(),
                });
            }
            if b.d.kind() != DialectKind::Postgres {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "ts_rank_cd (FTS) is Postgres-only",
                    dialect: b.d.name(),
                });
            }
            b.sql.push_str("ts_rank_cd(");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(", ");
            write_expr(b, &args[1], None)?;
            b.sql.push(')');
            Ok(())
        }

        // -------- text and math helpers --------
        F::LPad | F::RPad => write_pad(b, kind, args),
        F::Md5 | F::Sha1 | F::Sha256 => write_hash(b, kind, args),
        F::Position => write_position(b, args),
        F::Repeat => write_repeat(b, args),
        F::Reverse => {
            if args.len() != 1 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "REVERSE",
                    expected: "1",
                    got: args.len(),
                });
            }
            if b.d.kind() == DialectKind::Sqlite {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "REVERSE (SQLite has no built-in; reverse the string in Rust before binding)",
                    dialect: b.d.name(),
                });
            }
            write_call(b, "REVERSE", args)
        }
        F::Sign => write_sign(b, args),
        F::Power => {
            if args.len() != 2 {
                return Err(SqlError::FunctionArityMismatch {
                    func: "POWER",
                    expected: "2",
                    got: args.len(),
                });
            }
            // SQLite only has POWER and SQRT when built with
            // SQLITE_ENABLE_MATH_FUNCTIONS, which sqlx's default
            // build does not set.
            if b.d.kind() == DialectKind::Sqlite {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "POWER (SQLite needs SQLITE_ENABLE_MATH_FUNCTIONS at build time; not enabled in sqlx-sqlite default build)",
                    dialect: b.d.name(),
                });
            }
            write_call(b, "POWER", args)
        }
        F::Sqrt => {
            if b.d.kind() == DialectKind::Sqlite {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "SQRT (SQLite needs SQLITE_ENABLE_MATH_FUNCTIONS at build time; not enabled in sqlx-sqlite default build)",
                    dialect: b.d.name(),
                });
            }
            write_call_unary(b, "SQRT", args)
        }
        F::Sin | F::Cos | F::Tan | F::Atan2 => write_trig(b, kind, args),
        F::Radians => write_angle(b, "RADIANS", "0.017453292519943295", args),
        F::Degrees => write_angle(b, "DEGREES", "57.29577951308232", args),

        // -------- more math and date helpers --------
        F::Log => write_log(b, args),
        F::LogWithBase => write_log_with_base(b, args),
        F::Exp => write_exp(b, args),
        F::Pi => write_pi(b, args),
        F::Random => write_random(b, args),
        F::MakeInterval => write_make_interval(b, args),
        F::Age => write_age(b, args),
        F::TruncWithTz => write_trunc_with_tz(b, args),

        // -------- full-text search --------
        F::SetWeight => write_setweight(b, args),
        F::TsConcat => write_ts_concat(b, args),

        // -------- PostGIS, Postgres-only --------
        F::StDistance | F::StDWithin | F::StContains | F::StWithin | F::StIntersects => {
            write_spatial_fn(b, kind, args)
        }
    }
}

/// PostGIS `ST_*` functions. Postgres only; the others return
/// `OpNotSupportedInDialect`. Arity is checked here so a hand-built
/// `Expr::Function` fails before it reaches the database.
fn write_spatial_fn(b: &mut Sql<'_>, kind: ScalarFn, args: &[Expr]) -> Result<(), SqlError> {
    use crate::core::ScalarFn as F;
    let (name, arity): (&'static str, usize) = match kind {
        F::StDistance => ("ST_Distance", 2),
        F::StDWithin => ("ST_DWithin", 3),
        F::StContains => ("ST_Contains", 2),
        F::StWithin => ("ST_Within", 2),
        F::StIntersects => ("ST_Intersects", 2),
        _ => unreachable!("write_spatial_fn only handles ST_* variants"),
    };
    if args.len() != arity {
        return Err(SqlError::FunctionArityMismatch {
            func: name,
            expected: if arity == 3 { "3" } else { "2" },
            got: args.len(),
        });
    }
    if b.d.kind() != DialectKind::Postgres {
        return Err(SqlError::OpNotSupportedInDialect {
            op: match kind {
                F::StDistance => "ST_Distance (PostGIS) is Postgres-only",
                F::StDWithin => "ST_DWithin (PostGIS) is Postgres-only",
                F::StContains => "ST_Contains (PostGIS) is Postgres-only",
                F::StWithin => "ST_Within (PostGIS) is Postgres-only",
                _ => "ST_Intersects (PostGIS) is Postgres-only",
            },
            dialect: b.d.name(),
        });
    }
    write_call(b, name, args)
}

/// `LPAD(s, len, fill)` and `RPAD(s, len, fill)`. Native on PG and
/// MySQL; SQLite gets a `substr`-based stand-in.
fn write_pad(b: &mut Sql<'_>, kind: ScalarFn, args: &[Expr]) -> Result<(), SqlError> {
    use crate::core::ScalarFn as F;
    if args.len() != 3 {
        return Err(SqlError::FunctionArityMismatch {
            func: match kind {
                F::LPad => "LPAD",
                _ => "RPAD",
            },
            expected: "3",
            got: args.len(),
        });
    }
    let name = match kind {
        F::LPad => "LPAD",
        _ => "RPAD",
    };
    if b.d.kind() != DialectKind::Sqlite {
        return write_call_ints(b, name, args, &[1]);
    }
    // SQLite has no LPAD or RPAD, so build one from `len` copies of
    // the fill, `replace(printf('%.*c', len, ' '), ' ', fill)`:
    //   LPad: CASE WHEN length(s) >= len THEN substr(s, 1, len)
    //         ELSE substr(<copies>, 1, len - length(s)) || s END
    //   RPad: substr(s || <copies>, 1, len)
    // Both cut a too-long input on the right, as PG and MySQL do.
    let copies = |b: &mut Sql<'_>| -> Result<(), SqlError> {
        b.sql.push_str("replace(printf('%.*c', ");
        write_expr(b, &args[1], None)?;
        b.sql.push_str(", ' '), ' ', ");
        write_expr(b, &args[2], None)?;
        b.sql.push(')');
        Ok(())
    };
    if matches!(kind, F::LPad) {
        b.sql.push_str("CASE WHEN length(");
        write_expr(b, &args[0], None)?;
        b.sql.push_str(") >= ");
        write_expr(b, &args[1], None)?;
        b.sql.push_str(" THEN substr(");
        write_expr(b, &args[0], None)?;
        b.sql.push_str(", 1, ");
        write_expr(b, &args[1], None)?;
        b.sql.push_str(") ELSE substr(");
        copies(b)?;
        b.sql.push_str(", 1, ");
        write_expr(b, &args[1], None)?;
        b.sql.push_str(" - length(");
        write_expr(b, &args[0], None)?;
        b.sql.push_str(")) || ");
        write_expr(b, &args[0], None)?;
        b.sql.push_str(" END");
    } else {
        b.sql.push_str("substr(");
        write_expr(b, &args[0], None)?;
        b.sql.push_str(" || ");
        copies(b)?;
        b.sql.push_str(", 1, ");
        write_expr(b, &args[1], None)?;
        b.sql.push(')');
    }
    Ok(())
}

/// `MD5(s)`, `SHA1(s)` and `SHA256(s)`. PG uses `pgcrypto`'s
/// `digest` with `encode(…, 'hex')`, MySQL its own `MD5`/`SHA1`/
/// `SHA2`. SQLite has no hash function and returns an error.
fn write_hash(b: &mut Sql<'_>, kind: ScalarFn, args: &[Expr]) -> Result<(), SqlError> {
    use crate::core::ScalarFn as F;
    if args.len() != 1 {
        return Err(SqlError::FunctionArityMismatch {
            func: match kind {
                F::Md5 => "MD5",
                F::Sha1 => "SHA1",
                _ => "SHA256",
            },
            expected: "1",
            got: args.len(),
        });
    }
    if b.d.kind() == DialectKind::Sqlite {
        return Err(SqlError::OpNotSupportedInDialect {
            op: match kind {
                F::Md5 => "MD5 (SQLite has no built-in hash; hash before binding)",
                F::Sha1 => "SHA1 (SQLite has no built-in hash; hash before binding)",
                _ => "SHA256 (SQLite has no built-in hash; hash before binding)",
            },
            dialect: b.d.name(),
        });
    }
    if b.d.kind() == DialectKind::Postgres {
        // `md5()` is built in and returns hex; SHA1 and SHA256 need
        // pgcrypto's `digest()`.
        match kind {
            F::Md5 => {
                b.sql.push_str("md5(");
                write_expr(b, &args[0], None)?;
                b.sql.push(')');
            }
            F::Sha1 => {
                b.sql.push_str("encode(digest(");
                write_expr(b, &args[0], None)?;
                b.sql.push_str(", 'sha1'), 'hex')");
            }
            _ => {
                b.sql.push_str("encode(digest(");
                write_expr(b, &args[0], None)?;
                b.sql.push_str(", 'sha256'), 'hex')");
            }
        }
        Ok(())
    } else {
        // MySQL.
        match kind {
            F::Md5 => write_call(b, "MD5", args),
            F::Sha1 => write_call(b, "SHA1", args),
            _ => {
                b.sql.push_str("SHA2(");
                write_expr(b, &args[0], None)?;
                b.sql.push_str(", 256)");
                Ok(())
            }
        }
    }
}

/// `POSITION(needle, hay)`. Every dialect spells this differently.
fn write_position(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 2 {
        return Err(SqlError::FunctionArityMismatch {
            func: "POSITION",
            expected: "2",
            got: args.len(),
        });
    }
    let needle = &args[0];
    let hay = &args[1];
    match b.d.kind() {
        DialectKind::Postgres => {
            b.sql.push_str("POSITION(");
            write_expr(b, needle, None)?;
            b.sql.push_str(" IN ");
            write_expr(b, hay, None)?;
            b.sql.push(')');
        }
        DialectKind::Mysql => {
            b.sql.push_str("LOCATE(");
            write_expr(b, needle, None)?;
            // LOCATE takes its collation from the second argument, and the
            // default one ignores case and accents.
            b.sql.push_str(", CONVERT(");
            write_expr(b, hay, None)?;
            b.sql.push_str(" USING utf8mb4) COLLATE utf8mb4_bin)");
        }
        DialectKind::Sqlite => {
            // SQLite: INSTR(hay, needle) — argument order is reversed.
            b.sql.push_str("INSTR(");
            write_expr(b, hay, None)?;
            b.sql.push_str(", ");
            write_expr(b, needle, None)?;
            b.sql.push(')');
        }
    }
    Ok(())
}

/// `REPEAT(s, n)`. Native on PG and MySQL; SQLite builds it from
/// `zeroblob` and `replace`.
fn write_repeat(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 2 {
        return Err(SqlError::FunctionArityMismatch {
            func: "REPEAT",
            expected: "2",
            got: args.len(),
        });
    }
    if b.d.kind() == DialectKind::Sqlite {
        // `n` zero bytes in hex are `n` times `00`, each swapped for `s`.
        // `printf('%.*c')` would give one character for an `n` of 0.
        b.sql.push_str("replace(hex(zeroblob(");
        write_expr(b, &args[1], None)?;
        b.sql.push_str(")), '00', ");
        write_expr(b, &args[0], None)?;
        b.sql.push(')');
        return Ok(());
    }
    write_call_ints(b, "REPEAT", args, &[1])
}

/// `SIGN(x)`. Native on PG and MySQL; SQLite gets a CASE WHEN.
fn write_sign(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 1 {
        return Err(SqlError::FunctionArityMismatch {
            func: "SIGN",
            expected: "1",
            got: args.len(),
        });
    }
    if b.d.kind() != DialectKind::Sqlite {
        return write_call(b, "SIGN", args);
    }
    // The `0`, `1` and `-1` are inlined rather than bound, to keep
    // the parameter count down. No ELSE: NULL has no sign.
    b.sql.push_str("(CASE WHEN ");
    write_expr(b, &args[0], None)?;
    b.sql.push_str(" > 0 THEN 1 WHEN ");
    write_expr(b, &args[0], None)?;
    b.sql.push_str(" < 0 THEN -1 WHEN ");
    write_expr(b, &args[0], None)?;
    b.sql.push_str(" = 0 THEN 0 END)");
    Ok(())
}

/// `LN(x)`, the natural log. Same name on PG and MySQL. SQLite only
/// has it when built with `SQLITE_ENABLE_MATH_FUNCTIONS`, which
/// sqlx's default build does not set, so it returns an error.
fn write_log(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 1 {
        return Err(SqlError::FunctionArityMismatch {
            func: "LN",
            expected: "1",
            got: args.len(),
        });
    }
    if b.d.kind() == DialectKind::Sqlite {
        return Err(SqlError::OpNotSupportedInDialect {
            op: "LN (SQLite needs SQLITE_ENABLE_MATH_FUNCTIONS at build time; not enabled in sqlx-sqlite default build)",
            dialect: b.d.name(),
        });
    }
    write_call_unary(b, "LN", args)
}

/// `LOG(base, x)`. Native on PG and MySQL; SQLite errors, see
/// [`write_log`].
fn write_log_with_base(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 2 {
        return Err(SqlError::FunctionArityMismatch {
            func: "LOG",
            expected: "2",
            got: args.len(),
        });
    }
    if b.d.kind() == DialectKind::Sqlite {
        return Err(SqlError::OpNotSupportedInDialect {
            op: "LOG(base, x) (SQLite needs SQLITE_ENABLE_MATH_FUNCTIONS at build time)",
            dialect: b.d.name(),
        });
    }
    if b.d.kind() != DialectKind::Postgres {
        return write_call(b, "LOG", args);
    }
    // PG has only `log(numeric, numeric)`: a float goes through NUMERIC and back.
    let float = args
        .iter()
        .any(|a| matches!(expr_type(b, a), Some(FieldType::F32 | FieldType::F64)));
    if float {
        b.sql.push_str("CAST(");
    }
    b.sql.push_str("LOG(");
    write_numeric_arg(b, &args[0])?;
    b.sql.push_str(", ");
    write_numeric_arg(b, &args[1])?;
    b.sql.push(')');
    if float {
        b.sql.push_str(" AS DOUBLE PRECISION)");
    }
    Ok(())
}

/// `EXP(x)`. Native on PG and MySQL; SQLite errors, see
/// [`write_log`].
fn write_exp(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 1 {
        return Err(SqlError::FunctionArityMismatch {
            func: "EXP",
            expected: "1",
            got: args.len(),
        });
    }
    if b.d.kind() == DialectKind::Sqlite {
        return Err(SqlError::OpNotSupportedInDialect {
            op: "EXP (SQLite needs SQLITE_ENABLE_MATH_FUNCTIONS at build time; not enabled in sqlx-sqlite default build)",
            dialect: b.d.name(),
        });
    }
    write_call_unary(b, "EXP", args)
}

/// `SIN`, `COS`, `TAN` and `ATAN2`. Native on PG and MySQL; SQLite errors,
/// see [`write_log`].
fn write_trig(b: &mut Sql<'_>, kind: ScalarFn, args: &[Expr]) -> Result<(), SqlError> {
    use crate::core::ScalarFn as F;
    let (name, op) = match kind {
        F::Sin => ("SIN", "SIN (SQLite needs SQLITE_ENABLE_MATH_FUNCTIONS at build time; not enabled in sqlx-sqlite default build)"),
        F::Cos => ("COS", "COS (SQLite needs SQLITE_ENABLE_MATH_FUNCTIONS at build time; not enabled in sqlx-sqlite default build)"),
        F::Tan => ("TAN", "TAN (SQLite needs SQLITE_ENABLE_MATH_FUNCTIONS at build time; not enabled in sqlx-sqlite default build)"),
        F::Atan2 => ("ATAN2", "ATAN2 (SQLite needs SQLITE_ENABLE_MATH_FUNCTIONS at build time; not enabled in sqlx-sqlite default build)"),
        _ => unreachable!("write_trig only handles SIN, COS, TAN and ATAN2"),
    };
    let two = matches!(kind, F::Atan2);
    if args.len() != 1 + usize::from(two) {
        return Err(SqlError::FunctionArityMismatch {
            func: name,
            expected: if two { "2" } else { "1" },
            got: args.len(),
        });
    }
    if b.d.kind() == DialectKind::Sqlite {
        return Err(SqlError::OpNotSupportedInDialect {
            op,
            dialect: b.d.name(),
        });
    }
    write_call(b, name, args)
}

/// `RADIANS(x)` and `DEGREES(x)`. SQLite has neither, so `x` is multiplied by
/// `factor`.
fn write_angle(
    b: &mut Sql<'_>,
    name: &'static str,
    factor: &str,
    args: &[Expr],
) -> Result<(), SqlError> {
    if b.d.kind() != DialectKind::Sqlite || args.len() != 1 {
        return write_call_unary(b, name, args);
    }
    b.sql.push('(');
    write_expr(b, &args[0], None)?;
    b.sql.push_str(" * ");
    b.sql.push_str(factor);
    b.sql.push(')');
    Ok(())
}

/// `PI()`. SQLite has no such function, so the constant is inlined.
fn write_pi(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if !args.is_empty() {
        return Err(SqlError::FunctionArityMismatch {
            func: "PI",
            expected: "0",
            got: args.len(),
        });
    }
    if b.d.kind() == DialectKind::Sqlite {
        b.sql.push_str("3.141592653589793");
    } else {
        b.sql.push_str("PI()");
    }
    Ok(())
}

/// `RANDOM()` or `RAND()`. The value range differs per backend; see
/// [`crate::core::ScalarFn::Random`].
fn write_random(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if !args.is_empty() {
        return Err(SqlError::FunctionArityMismatch {
            func: "RANDOM",
            expected: "0",
            got: args.len(),
        });
    }
    match b.d.kind() {
        DialectKind::Postgres => b.sql.push_str("random()"),
        DialectKind::Mysql => b.sql.push_str("RAND()"),
        // SQLite returns a signed 64-bit integer, not a 0..1 float.
        DialectKind::Sqlite => b.sql.push_str("random()"),
    }
    Ok(())
}

/// `make_interval(years => …, months => …, …)`. Postgres only.
fn write_make_interval(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 6 {
        return Err(SqlError::FunctionArityMismatch {
            func: "MAKE_INTERVAL",
            expected: "6",
            got: args.len(),
        });
    }
    if b.d.kind() != DialectKind::Postgres {
        return Err(SqlError::OpNotSupportedInDialect {
            op: "MAKE_INTERVAL (PG-only; MySQL/SQLite have no native interval type — compute the duration app-side)",
            dialect: b.d.name(),
        });
    }
    let kws = ["years", "months", "days", "hours", "mins", "secs"];
    b.sql.push_str("make_interval(");
    for (i, kw) in kws.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        b.sql.push_str(kw);
        b.sql.push_str(" => ");
        // Only the seconds are a float.
        if *kw == "secs" {
            write_expr(b, &args[i], None)?;
        } else {
            write_int_arg(b, &args[i])?;
        }
    }
    b.sql.push(')');
    Ok(())
}

/// `AGE(ts1, ts2)`, the gap between two timestamps. The result type
/// differs: an `interval` on PG, a number of seconds elsewhere.
fn write_age(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 2 {
        return Err(SqlError::FunctionArityMismatch {
            func: "AGE",
            expected: "2",
            got: args.len(),
        });
    }
    match b.d.kind() {
        DialectKind::Postgres => {
            b.sql.push_str("age(");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(", ");
            write_expr(b, &args[1], None)?;
            b.sql.push(')');
        }
        DialectKind::Mysql => {
            // TIMESTAMPDIFF(a, b) returns b - a, so swap the args to
            // match PG's `age(ts1, ts2)` = ts1 - ts2 sign.
            b.sql.push_str("TIMESTAMPDIFF(SECOND, ");
            write_expr(b, &args[1], None)?;
            b.sql.push_str(", ");
            write_expr(b, &args[0], None)?;
            b.sql.push(')');
        }
        DialectKind::Sqlite => {
            b.sql.push_str("((julianday(");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(") - julianday(");
            write_expr(b, &args[1], None)?;
            b.sql.push_str(")) * 86400.0)");
        }
    }
    Ok(())
}

/// `date_trunc(unit, ts AT TIME ZONE tz)` and its equivalents.
/// `unit` and `tz` arrive as string literals from
/// [`crate::core::funcs::trunc_with_tz`] and are inlined, because
/// each dialect needs a different format token. Both are checked
/// against a safe charset first.
fn write_trunc_with_tz(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 3 {
        return Err(SqlError::FunctionArityMismatch {
            func: "TRUNC_WITH_TZ",
            expected: "3",
            got: args.len(),
        });
    }
    let (unit, tz) = match (&args[1], &args[2]) {
        (Expr::Literal(SqlValue::String(u)), Expr::Literal(SqlValue::String(z))) => {
            (u.as_str(), z.as_str())
        }
        _ => {
            return Err(SqlError::OpNotSupportedInDialect {
                op: "TRUNC_WITH_TZ requires string literals for `unit` and `tz` (build via funcs::trunc_with_tz)",
                dialect: b.d.name(),
            });
        }
    };
    let unit_lc = unit.to_ascii_lowercase();
    let kind = match unit_lc.as_str() {
        "year" => DateTimeKind::Year,
        "month" => DateTimeKind::Month,
        "day" => DateTimeKind::Day,
        "hour" => DateTimeKind::Hour,
        "minute" => DateTimeKind::Minute,
        "second" => DateTimeKind::Second,
        _ => {
            return Err(SqlError::OpNotSupportedInDialect {
                op: "TRUNC_WITH_TZ unit (allowed: year, month, day, hour, minute, second)",
                dialect: b.d.name(),
            })
        }
    };
    // The tz is inlined into the SQL, so restrict its characters.
    let safe_charset = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '+' | '-' | ':' | ' '))
    };
    if !safe_charset(tz) {
        return Err(SqlError::OpNotSupportedInDialect {
            op: "TRUNC_WITH_TZ tz contains characters outside the safe set [A-Za-z0-9_/+-: ]",
            dialect: b.d.name(),
        });
    }
    match b.d.kind() {
        DialectKind::Postgres => {
            b.sql.push_str("date_trunc('");
            b.sql.push_str(&unit_lc);
            b.sql.push_str("', ");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(" AT TIME ZONE '");
            b.sql.push_str(tz);
            b.sql.push_str("')");
        }
        DialectKind::Mysql => {
            // CONVERT_TZ needs a from/to pair; stored timestamps are
            // UTC. The DATE_FORMAT mask does the truncation.
            let mask = dialect::datetime_bucket_mask(kind, "%i", "%S");
            b.sql.push_str("DATE_FORMAT(CONVERT_TZ(");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(", '+00:00', '");
            b.sql.push_str(tz);
            b.sql.push_str("'), '");
            b.sql.push_str(&mask);
            b.sql.push_str("')");
        }
        DialectKind::Sqlite => {
            // SQLite has no timezone database, so `tz` is passed to
            // strftime as a modifier, usually a `±HH:MM` offset.
            let mask = dialect::datetime_bucket_mask(kind, "%M", "%S");
            b.sql.push_str("strftime('");
            b.sql.push_str(&mask);
            b.sql.push_str("', ");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(", '");
            b.sql.push_str(tz);
            b.sql.push_str("')");
        }
    }
    Ok(())
}

/// `setweight(<tsvector>, '<weight>')`. Postgres only. The weight
/// must sit in the SQL text, not in a bound parameter, so it arrives
/// as a string literal and is inlined after a check that it is one
/// of A, B, C or D.
fn write_setweight(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 2 {
        return Err(SqlError::FunctionArityMismatch {
            func: "setweight",
            expected: "2",
            got: args.len(),
        });
    }
    if b.d.kind() != DialectKind::Postgres {
        return Err(SqlError::OpNotSupportedInDialect {
            op: "setweight (FTS) is Postgres-only",
            dialect: b.d.name(),
        });
    }
    let weight = match &args[1] {
        Expr::Literal(SqlValue::String(w)) => w.as_str(),
        _ => {
            return Err(SqlError::OpNotSupportedInDialect {
                op: "setweight weight argument must be a string literal — build via fts::SearchVector::weighted",
                dialect: b.d.name(),
            });
        }
    };
    if !matches!(weight, "A" | "B" | "C" | "D") {
        return Err(SqlError::OpNotSupportedInDialect {
            op: "setweight weight must be one of 'A' | 'B' | 'C' | 'D'",
            dialect: b.d.name(),
        });
    }
    b.sql.push_str("setweight(");
    write_expr(b, &args[0], None)?;
    b.sql.push_str(", '");
    b.sql.push_str(weight);
    b.sql.push_str("')");
    Ok(())
}

/// `(a || b || c)`, Postgres tsvector concatenation. The other
/// backends tie full-text search to the schema — a FULLTEXT index on
/// MySQL, an FTS5 table on SQLite — so `||` has no meaning there.
fn write_ts_concat(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() < 2 {
        return Err(SqlError::FunctionArityMismatch {
            func: "ts_concat (||)",
            expected: ">= 2",
            got: args.len(),
        });
    }
    if b.d.kind() != DialectKind::Postgres {
        return Err(SqlError::OpNotSupportedInDialect {
            op: "tsvector `||` concatenation (FTS) is Postgres-only",
            dialect: b.d.name(),
        });
    }
    b.sql.push('(');
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(" || ");
        }
        write_expr(b, a, None)?;
    }
    b.sql.push(')');
    Ok(())
}

/// The quarter on SQLite. `strftime` has no quarter token, so derive
/// it from the month: `((month + 2) / 3)` gives 1 for January to
/// March, 2 for April to June, and so on.
fn write_extract_quarter_sqlite(b: &mut Sql<'_>, expr: &Expr) -> Result<(), SqlError> {
    b.sql.push_str("((CAST(strftime('%m', ");
    write_expr(b, expr, None)?;
    b.sql.push_str(") AS INTEGER) + 2) / 3)");
    Ok(())
}

/// The fields `EXTRACT` reads through `write_extract_int`; a new one has to be
/// spelled for every dialect before the match compiles.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExtractField {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    Week,
    Quarter,
}

impl ExtractField {
    /// The PG `EXTRACT` field and MySQL function name.
    fn name(self) -> &'static str {
        match self {
            Self::Year => "YEAR",
            Self::Month => "MONTH",
            Self::Day => "DAY",
            Self::Hour => "HOUR",
            Self::Minute => "MINUTE",
            Self::Second => "SECOND",
            Self::Week => "WEEK",
            Self::Quarter => "QUARTER",
        }
    }
}

/// Emit an `EXTRACT(<field> FROM x)` call. PG uses the standard
/// syntax with a cast to integer, MySQL has a function per field,
/// and SQLite goes through `strftime` plus a cast.
fn write_extract_int(b: &mut Sql<'_>, field: ExtractField, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 1 {
        return Err(SqlError::FunctionArityMismatch {
            func: "EXTRACT",
            expected: "1",
            got: args.len(),
        });
    }
    let field_name = field.name();
    match b.d.kind() {
        DialectKind::Postgres => {
            // EXTRACT returns NUMERIC; cast to INTEGER for return-type
            // parity with MySQL's per-field functions. SECOND has a
            // fraction the cast would round (59.7 to 60), so FLOOR it.
            let floor = field == ExtractField::Second;
            b.sql.push_str(if floor {
                "CAST(FLOOR(EXTRACT("
            } else {
                "CAST(EXTRACT("
            });
            b.sql.push_str(field_name);
            b.sql.push_str(" FROM ");
            write_pg_utc_arg(b, &args[0])?;
            b.sql.push_str(if floor {
                ")) AS INTEGER)"
            } else {
                ") AS INTEGER)"
            });
        }
        DialectKind::Mysql => {
            b.sql.push_str(field_name);
            b.sql.push('(');
            write_expr(b, &args[0], None)?;
            // Mode 3 is ISO 8601, as PG's EXTRACT(WEEK).
            b.sql.push_str(if field == ExtractField::Week {
                ", 3)"
            } else {
                ")"
            });
        }
        DialectKind::Sqlite => {
            let token = match field {
                ExtractField::Week => {
                    // ISO week: the day of year of this week's Thursday, over seven.
                    b.sql.push_str("((CAST(strftime('%j', date(");
                    write_expr(b, &args[0], None)?;
                    b.sql
                        .push_str(", '-3 days', 'weekday 4')) AS INTEGER) - 1) / 7 + 1)");
                    return Ok(());
                }
                // strftime has no quarter token, so derive it from the month.
                ExtractField::Quarter => return write_extract_quarter_sqlite(b, &args[0]),
                ExtractField::Year => "%Y",
                ExtractField::Month => "%m",
                ExtractField::Day => "%d",
                ExtractField::Hour => "%H",
                ExtractField::Minute => "%M",
                ExtractField::Second => "%S",
            };
            b.sql.push_str("CAST(strftime('");
            b.sql.push_str(token);
            b.sql.push_str("', ");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(") AS INTEGER)");
        }
    }
    Ok(())
}

/// Day of the week, normalised to PG's numbering: 0 is Sunday, 6 is
/// Saturday. MySQL's `DAYOFWEEK()` starts at 1, so subtract one.
/// SQLite's `strftime('%w')` already starts at 0.
fn write_extract_weekday(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 1 {
        return Err(SqlError::FunctionArityMismatch {
            func: "EXTRACT(WEEKDAY)",
            expected: "1",
            got: args.len(),
        });
    }
    match b.d.kind() {
        DialectKind::Postgres => {
            b.sql.push_str("CAST(EXTRACT(DOW FROM ");
            write_pg_utc_arg(b, &args[0])?;
            b.sql.push_str(") AS INTEGER)");
        }
        DialectKind::Mysql => {
            b.sql.push_str("(DAYOFWEEK(");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(") - 1)");
        }
        DialectKind::Sqlite => {
            b.sql.push_str("CAST(strftime('%w', ");
            write_expr(b, &args[0], None)?;
            b.sql.push_str(") AS INTEGER)");
        }
    }
    Ok(())
}

/// `a / b` as a decimal: NULL for a zero `b`, rounded to the same places on
/// every backend. Both sides get a type that cannot divide as integers.
fn write_decimal_div(b: &mut Sql<'_>, args: &[Expr]) -> Result<(), SqlError> {
    let [left, right] = args else {
        return Err(SqlError::FunctionArityMismatch {
            func: "DECIMAL_DIV",
            expected: "2",
            got: args.len(),
        });
    };
    // The scale also keeps PG from giving a large quotient few digits.
    let ty = match b.d.kind() {
        DialectKind::Postgres => "NUMERIC(65, 28)",
        DialectKind::Mysql => "DECIMAL(65, 28)",
        DialectKind::Sqlite => "REAL",
    };
    b.sql.push_str("ROUND(CAST(");
    write_expr(b, left, None)?;
    let _ = write!(b.sql, " AS {ty}) / NULLIF(CAST(");
    write_expr(b, right, None)?;
    let places = crate::core::funcs::DECIMAL_DIV_PLACES;
    let _ = write!(b.sql, " AS {ty}), 0), {places})");
    Ok(())
}

/// The first day of the `unit` that holds `args[0]`; see [`crate::core::Bucket`].
fn write_date_bucket(
    b: &mut Sql<'_>,
    unit: crate::core::DateKind,
    zone: crate::core::Zone,
    args: &[Expr],
) -> Result<(), SqlError> {
    let [source] = args else {
        return Err(SqlError::FunctionArityMismatch {
            func: "DATE_BUCKET",
            expected: "1",
            got: args.len(),
        });
    };
    let offset = zone.offset_secs();
    let is_date = match expr_type(b, source) {
        Some(FieldType::DateTime) => false,
        Some(FieldType::Date) if offset == 0 => true,
        Some(FieldType::Date) => {
            return Err(SqlError::DateBucket {
                reason: "a plain date has no time zone to shift",
            })
        }
        _ => {
            return Err(SqlError::DateBucket {
                reason: "the source is not a known date or time; wrap it in `cast`",
            })
        }
    };
    // Each place the dialect reads the source writes it again, binds included.
    const SOURCE: &str = "\u{1}";
    let read = match (b.d.kind(), is_date) {
        // Without a zone, so the session's TimeZone never counts.
        (DialectKind::Postgres, true) => format!("CAST({SOURCE} AS TIMESTAMP)"),
        (DialectKind::Postgres, false) => format!("({SOURCE} AT TIME ZONE 'UTC')"),
        _ => SOURCE.to_owned(),
    };
    let sql = b.d.date_bucket_sql(unit, &read, offset);
    for (i, part) in sql.split(SOURCE).enumerate() {
        if i > 0 {
            write_expr(b, source, None)?;
        }
        b.sql.push_str(part);
    }
    Ok(())
}

/// Write `NAME(arg, arg, …)`, for the functions every dialect spells
/// the same way.
fn write_call(b: &mut Sql<'_>, name: &str, args: &[Expr]) -> Result<(), SqlError> {
    write_call_ints(b, name, args, &[])
}

/// [`write_call`] whose arguments at the places `ints` are whole numbers.
fn write_call_ints(
    b: &mut Sql<'_>,
    name: &str,
    args: &[Expr],
    ints: &[usize],
) -> Result<(), SqlError> {
    b.sql.push_str(name);
    b.sql.push('(');
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        if ints.contains(&i) {
            write_int_arg(b, a)?;
        } else {
            write_expr(b, a, None)?;
        }
    }
    b.sql.push(')');
    Ok(())
}

fn int_literal(arg: &Expr) -> Option<i64> {
    match arg {
        Expr::Literal(SqlValue::I16(n)) => Some(i64::from(*n)),
        Expr::Literal(SqlValue::I32(n)) => Some(i64::from(*n)),
        Expr::Literal(SqlValue::I64(n)) => Some(*n),
        _ => None,
    }
}

/// An argument PG wants as `integer`: it finds no function for a `bigint`.
/// A literal binds as one type, since a cached statement keeps its first.
fn write_int_arg(b: &mut Sql<'_>, arg: &Expr) -> Result<(), SqlError> {
    if b.d.kind() != DialectKind::Postgres {
        return write_expr(b, arg, None);
    }
    if let Some(n) = int_literal(arg).and_then(|n| i32::try_from(n).ok()) {
        b.push_param(SqlValue::I32(n));
        return Ok(());
    }
    if matches!(expr_type(b, arg), Some(FieldType::I16 | FieldType::I32)) {
        return write_expr(b, arg, None);
    }
    b.sql.push_str("CAST(");
    write_expr(b, arg, None)?;
    b.sql.push_str(" AS INTEGER)");
    Ok(())
}

/// An argument PG wants as `numeric`. A literal binds as one type, as in
/// [`write_int_arg`].
fn write_numeric_arg(b: &mut Sql<'_>, arg: &Expr) -> Result<(), SqlError> {
    let literal = match arg {
        Expr::Literal(SqlValue::F32(n)) => Decimal::try_from(*n).ok(),
        Expr::Literal(SqlValue::F64(n)) => Decimal::try_from(*n).ok(),
        _ => int_literal(arg).map(Decimal::from),
    };
    if let Some(n) = literal {
        b.push_param(SqlValue::Decimal(n));
        return Ok(());
    }
    if expr_type(b, arg).is_some_and(|t| is_int(t) || t == FieldType::Decimal) {
        return write_expr(b, arg, None);
    }
    b.sql.push_str("CAST(");
    write_expr(b, arg, None)?;
    b.sql.push_str(" AS NUMERIC)");
    Ok(())
}

/// [`write_call`] for a one-argument function. The check only fires
/// for code that builds the IR by hand; the public builders already
/// take exactly one argument.
fn write_call_unary(b: &mut Sql<'_>, name: &'static str, args: &[Expr]) -> Result<(), SqlError> {
    if args.len() != 1 {
        return Err(SqlError::FunctionArityMismatch {
            func: name,
            expected: "1",
            got: args.len(),
        });
    }
    write_call(b, name, args)
}

/// `FLOOR` and `CEIL` for SQLite, whose bundled build has no math functions:
/// the nearest whole number, and one step back when it went the wrong way.
fn write_sqlite_whole(
    b: &mut Sql<'_>,
    step: &str,
    past: &str,
    args: &[Expr],
) -> Result<(), SqlError> {
    // `ROUND` makes a float of a whole number.
    if let [n] = args {
        if expr_type(b, n).is_some_and(is_int) {
            return write_expr(b, n, None);
        }
    }
    b.sql.push('(');
    write_call_unary(b, "ROUND", args)?;
    b.sql.push_str(step);
    b.sql.push('(');
    write_call_unary(b, "ROUND", args)?;
    b.sql.push_str(past);
    write_expr(b, &args[0], None)?;
    b.sql.push_str("))");
    Ok(())
}

// ---- DELETE ----

pub(super) fn write_delete(b: &mut Sql<'_>, query: &DeleteQuery) -> Result<(), SqlError> {
    b.scope_stack.push(Scope::plain(query.model));
    b.dml_target = Some(query.model.table);
    let r = (|| {
        b.sql.push_str("DELETE FROM ");
        b.write_model_target(query.model);
        write_where(b, &query.where_clause, Some(query.model))?;
        Ok(())
    })();
    b.scope_stack.pop();
    r
}

/// An owner `DELETE` and the junction deletes that must run before it,
/// in one transaction. Empty `links` when the dialect folded them in.
#[doc(hidden)]
pub struct DeletePlan {
    pub(crate) links: Vec<CompiledStatement>,
    pub(crate) owner: CompiledStatement,
    /// The delete, when it may cascade to an audited model's rows.
    pub(crate) cascade: Option<DeleteQuery>,
}

impl DeletePlan {
    /// Just the owner statement: no junction deletes, no cascade to audit.
    pub(crate) fn is_one_statement(&self) -> bool {
        self.links.is_empty() && self.cascade.is_none()
    }
}

/// Compile `query` with its generic M2M junction cleanup: one statement
/// with data-modifying CTEs where the dialect has them, else a list.
pub(crate) fn compile_delete_plan(
    d: &dyn Dialect,
    query: &DeleteQuery,
) -> Result<DeletePlan, SqlError> {
    let links = super::m2m::generic_m2m_links(query);
    let cascade = crate::orm::audit::cascade::reaches_audited(query.model).then(|| query.clone());
    if links.is_empty() || !d.supports_dml_in_cte() {
        return Ok(DeletePlan {
            links: links
                .iter()
                .map(|l| d.compile_delete(l))
                .collect::<Result<_, _>>()?,
            owner: d.compile_delete(query)?,
            cascade,
        });
    }
    // Every CTE reads the same snapshot, so each sees the owner rows.
    let mut b = Sql::new(d);
    b.sql.push_str("WITH ");
    for (i, link) in links.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        b.write_ident(&format!("_rustango_link{i}"));
        b.sql.push_str(" AS (");
        write_delete(&mut b, link)?;
        b.sql.push(')');
    }
    b.sql.push(' ');
    write_delete(&mut b, query)?;
    Ok(DeletePlan {
        links: Vec::new(),
        owner: b.finish()?,
        cascade,
    })
}

// ---- BULK UPDATE ----
//
// Postgres uses `UPDATE … FROM (VALUES …)`. MySQL has no equivalent
// shape, so its dialect returns a "not supported" error instead.

/// `bulk_update` for SQLite. SQLite has `UPDATE … FROM <subquery>`
/// since 3.33, but not Postgres' column-list alias on inline VALUES:
/// `AS __data(pk, col, …)` is a syntax error there. A CTE with
/// correlated subqueries works on every SQLite with CTE support.
pub(super) fn write_bulk_update_sqlite(
    b: &mut Sql<'_>,
    query: Cow<'_, BulkUpdateQuery>,
) -> Result<(), SqlError> {
    let (query, pk_field, rows) = split_bulk_update(query)?;

    // WITH __data(<pk>, <c1>, …) AS (VALUES (?, …), (?, …))
    b.sql.push_str("WITH __data(");
    b.write_ident(pk_field.column);
    for col in &query.update_columns {
        b.sql.push_str(", ");
        b.write_ident(col);
    }
    b.sql.push_str(") AS (VALUES ");
    let mut first_row = true;
    for row in rows {
        if !first_row {
            b.sql.push_str(", ");
        }
        first_row = false;
        b.sql.push('(');
        for (i, val) in row.enumerate() {
            if i > 0 {
                b.sql.push_str(", ");
            }
            b.push_param(val);
        }
        b.sql.push(')');
    }
    b.sql.push_str(") UPDATE ");
    b.write_model_target(query.model);
    b.sql.push_str(" SET ");
    let mut first_col = true;
    for col in &query.update_columns {
        if !first_col {
            b.sql.push_str(", ");
        }
        first_col = false;
        b.write_ident(col);
        b.sql.push_str(" = (SELECT ");
        b.write_ident(col);
        b.sql.push_str(" FROM __data WHERE __data.");
        b.write_ident(pk_field.column);
        b.sql.push_str(" = ");
        b.write_ident(query.model.table);
        b.sql.push('.');
        b.write_ident(pk_field.column);
        b.sql.push(')');
    }
    b.sql.push_str(" WHERE ");
    b.write_ident(pk_field.column);
    b.sql.push_str(" IN (SELECT ");
    b.write_ident(pk_field.column);
    b.sql.push_str(" FROM __data)");
    Ok(())
}

/// Check a bulk update's shape, then split its rows off as [`split_values`].
pub(super) fn split_bulk_update(
    query: Cow<'_, BulkUpdateQuery>,
) -> Result<
    (
        Cow<'_, BulkUpdateQuery>,
        &'static FieldSchema,
        ValueRows<'_>,
    ),
    SqlError,
> {
    if query.rows.is_empty() {
        return Err(SqlError::EmptyBulkInsert);
    }
    if query.update_columns.is_empty() {
        return Err(SqlError::EmptyUpdateSet);
    }
    let pk_field = query
        .model
        .primary_key()
        .ok_or(SqlError::MissingPrimaryKey)?;
    let (query, rows) = split_values(query);
    Ok((query, pk_field, rows.into()))
}

pub(super) fn write_bulk_update_pg(
    b: &mut Sql<'_>,
    query: Cow<'_, BulkUpdateQuery>,
) -> Result<(), SqlError> {
    let (query, pk_field, rows) = split_bulk_update(query)?;

    b.sql.push_str("UPDATE ");
    b.write_model_target(query.model);
    b.sql.push_str(" SET ");
    let mut first = true;
    for col in &query.update_columns {
        if !first {
            b.sql.push_str(", ");
        }
        first = false;
        b.write_ident(col);
        b.sql.push_str(" = __data.");
        b.write_ident(col);
    }
    b.sql.push_str(" FROM (VALUES ");
    // A NULL takes its column's cast: an all-NULL column in VALUES
    // is otherwise typed text. Only here does a vector NULL need one.
    let casts: Vec<Option<BindCast>> = std::iter::once(pk_field.column)
        .chain(query.update_columns.iter().copied())
        .map(|c| {
            let vector = query
                .model
                .field_by_column(c)
                .is_some_and(|f| matches!(f.ty, FieldType::Vector(_)));
            null_cast_for(b.d, query.model, c).or(vector.then_some(BindCast::Untyped("vector")))
        })
        .collect();
    let mut first_row = true;
    for row in rows {
        if !first_row {
            b.sql.push_str(", ");
        }
        first_row = false;
        b.sql.push('(');
        for (i, val) in row.enumerate() {
            if i > 0 {
                b.sql.push_str(", ");
            }
            b.push_param_typed(val, casts.get(i).copied().flatten());
        }
        b.sql.push(')');
    }
    b.sql.push_str(") AS __data(");
    b.write_ident(pk_field.column);
    for col in &query.update_columns {
        b.sql.push_str(", ");
        b.write_ident(col);
    }
    b.sql.push_str(") WHERE ");
    b.write_ident(query.model.table);
    b.sql.push('.');
    b.write_ident(pk_field.column);
    b.sql.push_str(" = __data.");
    b.write_ident(pk_field.column);
    Ok(())
}

// ---- WHERE / filters ----

pub(super) fn write_where(
    b: &mut Sql<'_>,
    where_clause: &WhereExpr,
    model: Option<&'static ModelSchema>,
) -> Result<(), SqlError> {
    if where_clause.is_empty() {
        return Ok(());
    }
    b.sql.push_str(" WHERE ");
    write_where_expr(b, where_clause, model)
}

pub(super) fn write_where_with_search(
    b: &mut Sql<'_>,
    where_clause: &WhereExpr,
    search: Option<&SearchClause>,
    model: Option<&'static ModelSchema>,
) -> Result<(), SqlError> {
    // A query with no column to match it matches nothing.
    let search = search.filter(|s| !s.query.is_empty());
    let has_search = search.is_some();
    let has_where = !where_clause.is_empty();
    if !has_where && !has_search {
        return Ok(());
    }
    b.sql.push_str(" WHERE ");
    // Parenthesized when search follows, so a top-level OR stays inside it.
    let wrap = has_where && has_search;
    if has_where {
        if wrap {
            b.sql.push('(');
        }
        write_where_expr(b, where_clause, model)?;
        if wrap {
            b.sql.push(')');
        }
    }
    if let Some(s) = search {
        if has_where {
            b.sql.push_str(" AND ");
        }
        if s.columns.is_empty() {
            b.sql.push_str("1 = 0");
            return Ok(());
        }
        // `write_ilike` picks each backend's case-insensitive LIKE:
        // native `ILIKE` on PG, `LOWER(col) LIKE LOWER(?)` elsewhere.
        //
        // Each column pushes its own param and placeholder. PG could
        // reuse one `$N`, but MySQL and SQLite bind positionally, so
        // a shared placeholder would leave every column after the
        // first bound to nothing.
        //
        // The query is escaped before the `%…%` wrap, and each column
        // gets the ESCAPE clause, so a `%` or `_` a user types
        // matches literally instead of acting as a wildcard.
        let pattern = format!("%{}%", crate::core::escape_like(&s.query));
        b.sql.push('(');
        for (i, col) in s.columns.iter().enumerate() {
            if i > 0 {
                b.sql.push_str(" OR ");
            }
            let placeholder = b.bind_bare(SqlValue::String(pattern.clone()));
            let qualified = render_qualified_col(b, col);
            let ty = model.and_then(|m| m.field_by_column(col)).map(|f| f.ty);
            b.d.write_ilike_typed(&mut b.sql, &qualified, ty, &placeholder, false);
            b.sql.push_str(LIKE_ESCAPE_CLAUSE);
        }
        b.sql.push(')');
    }
    Ok(())
}

/// Case-sensitive `<col> [NOT] LIKE <value>`. SQLite's LIKE folds ASCII
/// case, so there the pattern runs as the same GLOB.
fn write_like(
    b: &mut Sql<'_>,
    col: &str,
    ty: Option<FieldType>,
    value: SqlValue,
    negated: bool,
    escaped: bool,
) {
    if b.d.kind() == DialectKind::Sqlite {
        if let SqlValue::String(pattern) = &value {
            let p = b.bind(SqlValue::String(like_to_glob(pattern, escaped)));
            b.sql.push_str(&b.d.like_operand(col, ty));
            b.sql
                .push_str(if negated { " NOT GLOB " } else { " GLOB " });
            b.sql.push_str(&p);
            return;
        }
    }
    let p = b.bind(value);
    b.d.write_like_typed(&mut b.sql, col, ty, &p, negated);
    if escaped {
        b.sql.push_str(LIKE_ESCAPE_CLAUSE);
    }
}

/// A LIKE pattern as GLOB: `%` → `*`, `_` → `?`, and GLOB's own `*?[`
/// as literals. `escaped` reads the `!` escape of [`LIKE_ESCAPE_CLAUSE`].
fn like_to_glob(pattern: &str, escaped: bool) -> String {
    let literal = |out: &mut String, c: char| match c {
        '*' | '?' | '[' => {
            out.push('[');
            out.push(c);
            out.push(']');
        }
        c => out.push(c),
    };
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '!' if escaped => {
                if let Some(next) = chars.next() {
                    literal(&mut out, next);
                }
            }
            '%' => out.push('*'),
            '_' => out.push('?'),
            c => literal(&mut out, c),
        }
    }
    out
}

/// `expr` with its values inline, for DDL. Every value goes through
/// [`Sql::bind_bare`], so one that stays a bind fails here.
///
/// # Errors
/// Why a value cannot be written, or what the writer refuses.
#[cfg(feature = "_dynmodels")]
pub(crate) fn inline_condition(
    d: &dyn Dialect,
    expr: &WhereExpr,
    model: &'static ModelSchema,
    columns: &[&str],
) -> Result<String, String> {
    inline(d, model, columns, |b| {
        write_where_expr(b, expr, Some(model))
    })
}

/// As [`inline_condition`], for the expression of a generated column.
#[cfg(feature = "_dynmodels")]
pub(crate) fn inline_expr(
    d: &dyn Dialect,
    expr: &Expr,
    model: &'static ModelSchema,
    columns: &[&str],
) -> Result<String, String> {
    inline(d, model, columns, |b| write_expr(b, expr, None))
}

/// `query` with its values inline and the names of `columns`, for a view.
///
/// # Errors
/// As [`inline_condition`].
#[cfg(feature = "_dynmodels")]
pub(crate) fn inline_query(
    d: &dyn Dialect,
    query: &AggregateQuery,
    columns: &[&str],
) -> Result<String, String> {
    let sql = inline(d, query.model, columns, |b| {
        write_aggregate_as(b, query, Scope::plain(query.model))
    })?;
    // SQLite takes a view with any name in it and fails at the first read.
    match sql.contains(COLUMN_SLOT) {
        true => Err("a column of the query has no name".to_owned()),
        false => Ok(sql),
    }
}

/// `INSERT INTO <target> (<columns>) <query>`.
///
/// # Errors
/// What the writer refuses.
#[cfg(feature = "_dynmodels")]
pub(crate) fn compile_fill(
    d: &dyn Dialect,
    target: &'static ModelSchema,
    columns: &[&str],
    query: &AggregateQuery,
    limit: Duration,
) -> Result<CompiledStatement, SqlError> {
    let mut b = Sql::new(d);
    b.limit_run_time(Some(limit));
    write_insert_head(&mut b, target, columns);
    write_aggregate_as(&mut b, query, Scope::plain(query.model))?;
    b.finish()
}

/// `query`, stopped by MySQL and MariaDB after `limit`.
///
/// # Errors
/// What the writer refuses.
#[cfg(feature = "_dynmodels")]
pub(crate) fn compile_answer(
    d: &dyn Dialect,
    query: &AggregateQuery,
    limit: Duration,
) -> Result<CompiledStatement, SqlError> {
    let mut b = Sql::new(d);
    b.limit_run_time(Some(limit));
    write_aggregate(&mut b, query)?;
    b.finish()
}

/// `query` as the view `name` of `columns`, in statements to run in this order. `invoker`:
/// a PostgreSQL server knows `security_invoker`, so the reader's rights count.
#[cfg(feature = "_dynmodels")]
pub(crate) fn create_view(
    d: &dyn Dialect,
    name: &str,
    columns: &[String],
    query: &str,
    invoker: bool,
) -> Vec<String> {
    let view = d.quote_ident(name);
    let columns: Vec<String> = columns.iter().map(|c| d.quote_ident(c)).collect();
    let columns = columns.join(", ");
    match d.kind() {
        DialectKind::Mysql => vec![format!(
            "CREATE OR REPLACE SQL SECURITY INVOKER VIEW {view} ({columns}) AS {query}"
        )],
        DialectKind::Postgres if invoker => vec![format!(
            "CREATE VIEW {view} ({columns}) WITH (security_invoker = true) AS {query}"
        )],
        DialectKind::Postgres => vec![format!("CREATE VIEW {view} ({columns}) AS {query}")],
        DialectKind::Sqlite => vec![
            drop_view(d, name),
            format!("CREATE VIEW {view} ({columns}) AS {query}"),
        ],
    }
}

#[cfg(feature = "_dynmodels")]
pub(crate) fn drop_view(d: &dyn Dialect, name: &str) -> String {
    format!("DROP VIEW IF EXISTS {}", d.quote_ident(name))
}

#[cfg(feature = "_dynmodels")]
fn inline(
    d: &dyn Dialect,
    model: &'static ModelSchema,
    columns: &[&str],
    write: impl FnOnce(&mut Sql<'_>) -> Result<(), SqlError>,
) -> Result<String, String> {
    let mut b = Sql::new(d);
    b.literals = Some(None);
    // Date functions ask for a column's type.
    b.scope_stack.push(Scope::plain(model));
    b.columns = columns;
    write(&mut b).map_err(|e| e.to_string())?;
    b.too_long();
    match (b.literals.flatten(), b.params.is_empty()) {
        (None, true) => Ok(b.sql),
        (why, _) => Err(why.unwrap_or("a value stayed a bind").to_owned()),
    }
}

pub(super) fn write_where_expr(
    b: &mut Sql<'_>,
    expr: &WhereExpr,
    model: Option<&'static ModelSchema>,
) -> Result<(), SqlError> {
    match expr {
        WhereExpr::Predicate(filter) => write_filter(b, filter, model),
        WhereExpr::ColumnCompare(cf) => write_column_compare(b, cf, model),
        // A nested empty AND is TRUE; the top level skips WHERE instead.
        WhereExpr::And(items) if items.is_empty() => {
            b.sql.push_str("1 = 1");
            Ok(())
        }
        WhereExpr::And(items) => write_joined(b, items, " AND ", model),
        WhereExpr::Or(items) => {
            if items.is_empty() {
                return Err(SqlError::EmptyOrBranch);
            }
            write_joined(b, items, " OR ", model)
        }
        WhereExpr::Xor(items) => write_xor(b, items, model),
        WhereExpr::Not(child) => {
            b.sql.push_str("NOT (");
            write_where_expr(b, child, model)?;
            b.sql.push(')');
            Ok(())
        }
        WhereExpr::Exists(subq) => {
            b.sql.push_str("EXISTS (");
            b.with_derived_dml_target(2, |b| write_select(b, subq))?;
            b.sql.push(')');
            Ok(())
        }
        WhereExpr::NotExists(subq) => {
            b.sql.push_str("NOT EXISTS (");
            b.with_derived_dml_target(2, |b| write_select(b, subq))?;
            b.sql.push(')');
            Ok(())
        }
        WhereExpr::InSubquery {
            column,
            negated,
            subquery,
        } => {
            let qualified = render_qualified_col(b, column);
            b.sql.push_str(&qualified);
            b.sql.push_str(if *negated { " NOT IN (" } else { " IN (" });
            let limited = subquery.limit.is_some()
                || subquery.offset.is_some()
                || subquery.compound_limit.is_some()
                || subquery.compound_offset.is_some();
            // Only a subquery reading the write's target needs it (1093). A
            // correlated one stays a plain IN and fails 1093: MySQL re-runs a
            // correlated derived table per row, seeing the write's own changes.
            let outer_read = mem::take(&mut b.read_dml_target);
            let outer_reach = b.outer_reach.take();
            let start = b.sql.len();
            write_select(b, subquery)?;
            let reads_target = b.read_dml_target;
            let correlated = b.outer_reach.is_some_and(|d| d <= b.scope_stack.len());
            b.outer_reach = match (outer_reach, b.outer_reach) {
                (Some(a), Some(c)) => Some(a.min(c)),
                (a, c) => a.or(c),
            };
            let wrap = (limited || reads_target)
                && !(reads_target && correlated)
                && b.d.in_subquery_limit_needs_derived_table();
            // A materialized derived table hides its read from the enclosing query.
            b.read_dml_target = outer_read || (reads_target && !wrap);
            if wrap {
                b.sql.insert_str(start, "SELECT * FROM (");
                b.sql.push_str(") AS ");
                b.write_ident("_rustango_in");
            }
            b.sql.push(')');
            Ok(())
        }
        WhereExpr::ExprCompare { lhs, op, rhs } => write_expr_compare(b, lhs, *op, rhs),
        WhereExpr::RelExists {
            table,
            correlation,
            negated,
        } => {
            b.sql
                .push_str(if *negated { "NOT EXISTS (" } else { "EXISTS (" });
            b.sql.push_str("SELECT 1 FROM ");
            b.with_derived_dml_target(1, |b| write_rel_correlation(b, table, correlation))?;
            b.sql.push(')');
            Ok(())
        }
    }
}

/// Write `<table> WHERE <correlation>`, tying a raw-table relation
/// subquery back to the enclosing row. These nodes hold no
/// [`SelectQuery`] and push no scope frame, so the enclosing query is
/// the **top** of the stack — unlike [`Expr::OuterRef`], which looks
/// one frame down.
fn write_rel_correlation(
    b: &mut Sql<'_>,
    table: &str,
    correlation: &RelCorrelation,
) -> Result<(), SqlError> {
    let outer_table = match b.scope_stack.last() {
        Some(s) => s.name,
        // These only appear inside a query that pushed a frame.
        None => {
            return Err(SqlError::OuterRefOutsideSubquery {
                column: "<relation>",
            })
        }
    };
    b.read_outer(b.scope_stack.len());
    // A self relation must not hide the outer row.
    let alias = (table == outer_table).then_some(SELF_ALIAS);
    b.write_table_in(schema_of_table(table), table, alias);
    let base_table = table;
    let table = alias.unwrap_or(table);
    b.sql.push_str(" WHERE ");
    // Only a polymorphic child or an M2M target is a model's own rows; a
    // junction is bookkeeping.
    let scoped = match correlation {
        RelCorrelation::Fk { ct, .. } => ct.is_some(),
        RelCorrelation::Membership { .. } => true,
    };
    let written: Result<(), SqlError> = match correlation {
        RelCorrelation::Fk {
            fk_column,
            outer_column,
            ct,
        } => {
            // <table>.<fk_column> = <outer>.<outer_column>
            b.write_ident(table);
            b.sql.push('.');
            b.write_ident(fk_column);
            b.sql.push_str(" = ");
            b.write_ident(outer_table);
            b.sql.push('.');
            b.write_ident(outer_column);
            // Generic-FK content-type check.
            if let Some(ct) = ct {
                b.sql.push_str(" AND ");
                b.write_ident(table);
                b.sql.push('.');
                b.write_ident(ct.ct_column);
                b.sql.push_str(" = (SELECT ");
                b.write_ident(ct.ct_pk);
                b.sql.push_str(" FROM ");
                b.write_table(ct.ct_table, None);
                b.sql.push_str(" WHERE ");
                b.write_ident(ct.ct_app_col);
                b.sql.push_str(" = ");
                b.push_param(SqlValue::String(ct.app_label.to_owned()));
                b.sql.push_str(" AND ");
                b.write_ident(ct.ct_name_col);
                b.sql.push_str(" = ");
                b.push_param(SqlValue::String(ct.model_name.clone()));
                b.sql.push(')');
            }
            Ok(())
        }
        RelCorrelation::Membership {
            target_pk,
            through,
            dst_col,
            src_col,
            outer_column,
        } => {
            // <table>.<target_pk> IN
            //   (SELECT <dst_col> FROM <through> WHERE <src_col> = <outer>.<outer_column>)
            b.write_ident(table);
            b.sql.push('.');
            b.write_ident(target_pk);
            b.sql.push_str(" IN (SELECT ");
            b.write_ident(dst_col);
            b.sql.push_str(" FROM ");
            // One subquery deeper, so never derived (see `with_derived_dml_target`).
            let derive = b.derive_dml_target.take();
            b.write_table_in(schema_of_table(through), through, None);
            b.derive_dml_target = derive;
            b.sql.push_str(" WHERE ");
            b.write_ident(through);
            b.sql.push('.');
            b.write_ident(src_col);
            b.sql.push_str(" = ");
            b.write_ident(outer_table);
            b.sql.push('.');
            b.write_ident(outer_column);
            b.sql.push(')');
            Ok(())
        }
    };
    written?;
    if scoped {
        write_rel_scopes(b, base_table, alias)?;
    }
    Ok(())
}

/// ` AND <scope>` for each global scope of the model owning `table`: these
/// nodes carry no [`SelectQuery`], so the writer looks the model up. `alias`
/// is the FROM name, when it is not `table`.
fn write_rel_scopes(
    b: &mut Sql<'_>,
    table: &str,
    alias: Option<&'static str>,
) -> Result<(), SqlError> {
    let Some(model) = ModelEntry::for_table(table).map(|e| e.schema) else {
        return Ok(());
    };
    let scopes = model.global_scope_exprs(&[]);
    if scopes.is_empty() {
        return Ok(());
    }
    let name = alias.unwrap_or(model.table);
    b.scope_stack.push(Scope { model, name });
    let mut r = Ok(());
    for scope in &scopes {
        b.sql.push_str(" AND ");
        r = write_where_expr(b, scope, Some(model));
        if r.is_err() {
            break;
        }
    }
    b.scope_stack.pop();
    r
}

/// `= NULL` matches no row, so an `Eq` / `Ne` against NULL is written
/// `IS NULL` / `IS NOT NULL`, the rule for every predicate.
fn null_test(op: Op, value: &SqlValue) -> Option<&'static str> {
    match (op, value) {
        (Op::Eq, SqlValue::Null) => Some(" IS NULL"),
        (Op::Ne, SqlValue::Null) => Some(" IS NOT NULL"),
        _ => None,
    }
}

/// Emit `<lhs> <op> <rhs>` for [`WhereExpr::ExprCompare`].
///
/// Handles the binary comparisons plus `IN`, `BETWEEN`, `IS NULL` and
/// `LIKE`, which every dialect accepts in HAVING. `ILIKE` goes
/// through the dialect's `write_ilike`, so non-PG backends fall back
/// to `LOWER(a) LIKE LOWER(b)`.
///
/// JSON operators and the null-safe comparisons do not work against
/// an aggregate left-hand side. `AggregateBuilder::filter` rejects
/// them at build time with
/// [`crate::core::QueryError::HavingOpNotSupported`].
fn write_expr_compare(b: &mut Sql<'_>, lhs: &Expr, op: Op, rhs: &Expr) -> Result<(), SqlError> {
    if let Expr::JsonPath { source, path, as_ } = lhs {
        if as_.is_typed() {
            return write_typed_json_compare(b, source, path, *as_, op, rhs);
        }
    }
    if let Expr::Literal(v) = rhs {
        if let Some(test) = null_test(op, v) {
            write_expr(b, lhs, None)?;
            b.sql.push_str(test);
            return Ok(());
        }
    }
    let binary_op_str = match op {
        Op::Eq => Some(" = "),
        Op::Ne => Some(" <> "),
        Op::Lt => Some(" < "),
        Op::Lte => Some(" <= "),
        Op::Gt => Some(" > "),
        Op::Gte => Some(" >= "),
        _ => None,
    };
    if write_sqlite_json_value_eq(b, lhs, op, rhs)? {
        return Ok(());
    }
    if let Some(kw) = binary_op_str {
        let start = b.sql.len();
        write_expr(b, lhs, None)?;
        // A SQLite JSON path reads an SQL value, compared via `json_extract`.
        let sqlite_path = b.d.kind() == DialectKind::Sqlite && matches!(lhs, Expr::JsonPath { .. });
        if let (Expr::Literal(v @ SqlValue::Json(_)), false) = (rhs, sqlite_path) {
            let lhs_sql = b.sql.split_off(start);
            if try_json_eq(b, &lhs_sql, op, v) {
                return Ok(());
            }
            b.sql.push_str(&lhs_sql);
        }
        b.sql.push_str(kw);
        return write_compare_rhs(b, lhs, rhs);
    }
    // Lookups that span a relation, such as `author__name__contains`,
    // land here. The lhs is typed so Postgres can cast a non-text column.
    if matches!(op, Op::Like | Op::NotLike | Op::LikeEscaped) {
        let lhs_start = b.sql.len();
        write_expr(b, lhs, None)?;
        let lhs_str = b.sql.split_off(lhs_start);
        let ty = expr_type(b, lhs);
        let (negated, escaped) = (matches!(op, Op::NotLike), matches!(op, Op::LikeEscaped));
        if let Expr::Literal(v) = rhs {
            write_like(b, &lhs_str, ty, v.clone(), negated, escaped);
            return Ok(());
        }
        // SQLite's LIKE ignores case, and only a literal can become a GLOB.
        if b.d.kind() == DialectKind::Sqlite {
            return Err(SqlError::OpNotSupportedInDialect {
                op: "case-sensitive LIKE with non-literal RHS",
                dialect: b.d.name(),
            });
        }
        let p_start = b.sql.len();
        write_expr(b, rhs, None)?;
        let p = b.sql.split_off(p_start);
        b.d.write_like_typed(&mut b.sql, &lhs_str, ty, &p, negated);
        if escaped {
            b.sql.push_str(LIKE_ESCAPE_CLAUSE);
        }
        return Ok(());
    }

    match op {
        Op::Search => {
            // PG full-text match, `<tsvector> @@ <tsquery>`. MySQL's
            // MATCH … AGAINST and SQLite's FTS5 tables do not work on
            // bare expressions, so `require_op` rejects them.
            require_op(b.d, op)?;
            write_expr(b, lhs, None)?;
            b.sql.push_str(" @@ ");
            write_expr(b, rhs, None)?;
            Ok(())
        }
        Op::ILike | Op::NotILike | Op::ILikeEscaped => {
            // `ILikeEscaped` is `ILike` with an ESCAPE clause added.
            require_op(
                b.d,
                if matches!(op, Op::ILikeEscaped) {
                    Op::ILike
                } else {
                    op
                },
            )?;
            // Write the lhs first so its binds land before the rhs
            // literal: MySQL and SQLite bind in text order. Then take
            // that SQL back out of the buffer, bind the rhs, and let
            // the dialect compose the final comparison.
            let lhs_start = b.sql.len();
            write_expr(b, lhs, None)?;
            let lhs_str = b.sql.split_off(lhs_start);
            let Expr::Literal(v) = rhs else {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "ILIKE with non-literal RHS in ExprCompare",
                    dialect: b.d.name(),
                });
            };
            let p = b.bind_bare(v.clone());
            let ty = expr_type(b, lhs);
            b.d.write_ilike_typed(&mut b.sql, &lhs_str, ty, &p, matches!(op, Op::NotILike));
            if matches!(op, Op::ILikeEscaped) {
                b.sql.push_str(LIKE_ESCAPE_CLAUSE);
            }
            Ok(())
        }
        Op::In | Op::NotIn => {
            let Expr::Literal(SqlValue::List(elements)) = rhs else {
                return Err(SqlError::InRequiresList);
            };
            if elements.is_empty() {
                write_empty_in(b, op);
                return Ok(());
            }
            write_expr(b, lhs, None)?;
            let ty = expr_type(b, lhs);
            write_in_list(b, op, elements, lhs_cast(b, lhs), ty);
            Ok(())
        }
        Op::Between | Op::NotBetween => {
            let Expr::Literal(SqlValue::List(bounds)) = rhs else {
                return Err(SqlError::BetweenRequiresTwoElementList);
            };
            if bounds.len() != 2 {
                return Err(SqlError::BetweenRequiresTwoElementList);
            }
            write_expr(b, lhs, None)?;
            b.sql.push_str(if matches!(op, Op::NotBetween) {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            });
            let cast = lhs_cast(b, lhs);
            b.push_param_typed(bounds[0].clone(), cast);
            b.sql.push_str(" AND ");
            b.push_param_typed(bounds[1].clone(), cast);
            Ok(())
        }
        Op::IsNull => {
            let Expr::Literal(SqlValue::Bool(is_null)) = rhs else {
                return Err(SqlError::IsNullRequiresBool);
            };
            write_expr(b, lhs, None)?;
            b.sql
                .push_str(if *is_null { " IS NULL" } else { " IS NOT NULL" });
            Ok(())
        }
        // Regex, trigram, JSON, array and range ops: as on a plain column.
        _ => {
            let Expr::Literal(v) = rhs else {
                return Err(SqlError::OpNotSupportedInDialect {
                    op: "non-binary comparison with non-literal RHS in ExprCompare",
                    dialect: b.d.name(),
                });
            };
            let lhs_start = b.sql.len();
            if op != Op::JsonContains || !write_sqlite_json_node(b, lhs)? {
                write_expr(b, lhs, None)?;
            }
            let lhs_str = b.sql.split_off(lhs_start);
            let (ty, cast) = (expr_type(b, lhs), lhs_cast(b, lhs));
            write_lhs_op(b, &lhs_str, op, v, ty, cast)
        }
    }
}

/// The bind cast of the column `lhs` is, own or over a relation: a citext
/// column compared with plain text would match by case.
fn lhs_cast(b: &Sql<'_>, lhs: &Expr) -> Option<BindCast> {
    match lhs {
        Expr::Column(c) => b.column_model().and_then(|m| null_cast_for(b.d, m, c)),
        Expr::AliasedColumn { alias, column } => {
            alias_model(b, alias).and_then(|m| null_cast_for(b.d, m, column))
        }
        _ => None,
    }
}

/// The cast to `ty` for a value that binds without a type of its own.
fn untyped_cast(b: &Sql<'_>, ty: Option<FieldType>) -> Option<BindCast> {
    b.d.null_cast(ty?).map(BindCast::Untyped)
}

/// The right side of `<lhs> <op> <rhs>`. SQLite's `json_extract` gives an
/// SQL value, so a JSON literal is unwrapped the same way; its as-text path
/// has no affinity, so a number gets NUMERIC to compare as one.
fn write_compare_rhs(b: &mut Sql<'_>, lhs: &Expr, rhs: &Expr) -> Result<(), SqlError> {
    let (Expr::JsonPath { as_, .. }, Expr::Literal(v)) = (lhs, rhs) else {
        return write_expr(b, rhs, lhs_cast(b, lhs));
    };
    let as_text = *as_ == JsonAs::Text;
    let (open, close) = match (as_text, v) {
        _ if b.d.kind() != DialectKind::Sqlite => return write_expr(b, rhs, None),
        (false, SqlValue::Json(_)) => ("json_extract(", ", '$')"),
        (
            true,
            SqlValue::I16(_)
            | SqlValue::I32(_)
            | SqlValue::I64(_)
            | SqlValue::F32(_)
            | SqlValue::F64(_),
        ) => ("CAST(", " AS NUMERIC)"),
        _ => return write_expr(b, rhs, None),
    };
    b.sql.push_str(open);
    b.push_param(v.clone());
    b.sql.push_str(close);
    Ok(())
}

/// Write `<col> <op> <rhs>` for a [`crate::core::ColumnFilter`].
/// Only binary comparisons fit this shape; anything else is a
/// builder bug and gives [`SqlError::OpNotSupportedInDialect`].
fn write_column_compare(
    b: &mut Sql<'_>,
    cf: &crate::core::ColumnFilter,
    _model: Option<&'static ModelSchema>,
) -> Result<(), SqlError> {
    let qualified = render_qualified_col(b, cf.column);
    b.sql.push_str(&qualified);
    if let Expr::Literal(v) = &cf.rhs {
        if let Some(test) = null_test(cf.op, v) {
            b.sql.push_str(test);
            return Ok(());
        }
    }
    let op_str = match cf.op {
        Op::Eq => " = ",
        Op::Ne => " <> ",
        Op::Lt => " < ",
        Op::Lte => " <= ",
        Op::Gt => " > ",
        Op::Gte => " >= ",
        _ => {
            return Err(SqlError::OpNotSupportedInDialect {
                op: "non-binary comparison in ColumnCompare",
                dialect: b.d.name(),
            });
        }
    };
    b.sql.push_str(op_str);
    let cast = lhs_cast(b, &Expr::Column(cf.column));
    write_expr(b, &cf.rhs, cast)
}

fn write_joined(
    b: &mut Sql<'_>,
    items: &[WhereExpr],
    sep: &str,
    model: Option<&'static ModelSchema>,
) -> Result<(), SqlError> {
    let mut first = true;
    for child in items {
        if !first {
            b.sql.push_str(sep);
        }
        first = false;
        write_child(b, child, model)?;
    }
    Ok(())
}

fn write_child(
    b: &mut Sql<'_>,
    expr: &WhereExpr,
    model: Option<&'static ModelSchema>,
) -> Result<(), SqlError> {
    match expr {
        WhereExpr::Predicate(filter) => write_filter(b, filter, model),
        WhereExpr::ColumnCompare(cf) => write_column_compare(b, cf, model),
        // These leaves already write their own parens, or are flat,
        // so they need no extra layer.
        WhereExpr::Exists(_)
        | WhereExpr::NotExists(_)
        | WhereExpr::InSubquery { .. }
        | WhereExpr::ExprCompare { .. }
        | WhereExpr::RelExists { .. } => write_where_expr(b, expr, model),
        WhereExpr::And(_) | WhereExpr::Or(_) | WhereExpr::Xor(_) | WhereExpr::Not(_) => {
            b.sql.push('(');
            write_where_expr(b, expr, model)?;
            b.sql.push(')');
            Ok(())
        }
    }
}

/// Emit a [`WhereExpr::Xor`] node, which is true when an odd number
/// of its operands are true — what `Q(a) ^ Q(b)` builds. Only MySQL
/// has a logical XOR, so the writer rewrites it in portable SQL:
///
/// * 0 children: [`SqlError::EmptyXorBranch`]. A predicate that can
///   never be true is almost always a mistake.
/// * 1 child: the child itself.
/// * 2 or more: `((CASE WHEN q1 THEN 1 ELSE 0 END) + … ) % 2 = 1`.
///   Every child is evaluated once, and a NULL child counts as false.
fn write_xor(
    b: &mut Sql<'_>,
    items: &[WhereExpr],
    model: Option<&'static ModelSchema>,
) -> Result<(), SqlError> {
    match items.len() {
        0 => Err(SqlError::EmptyXorBranch),
        1 => write_where_expr(b, &items[0], model),
        _ => {
            // `write_child` so a composite child is parenthesized
            // before the `THEN 1`.
            b.sql.push('(');
            let mut first = true;
            for child in items {
                if !first {
                    b.sql.push_str(" + ");
                }
                first = false;
                b.sql.push_str("(CASE WHEN ");
                write_child(b, child, model)?;
                b.sql.push_str(" THEN 1 ELSE 0 END)");
            }
            b.sql.push_str(") % 2 = 1");
            Ok(())
        }
    }
}

#[allow(clippy::too_many_lines)] // The op match arms inflate this; splitting per op group hurts readability.
fn write_filter(
    b: &mut Sql<'_>,
    filter: &Filter,
    model: Option<&'static ModelSchema>,
) -> Result<(), SqlError> {
    let qualified_col = render_qualified_col(b, filter.column);
    if let Some(test) = null_test(filter.op, &filter.value) {
        b.sql.push_str(&qualified_col);
        b.sql.push_str(test);
        return Ok(());
    }
    if try_json_eq(b, &qualified_col, filter.op, &filter.value) {
        return Ok(());
    }
    let cast = model.and_then(|m| null_cast_for(b.d, m, filter.column));
    let ty = model
        .and_then(|m| m.field_by_column(filter.column))
        .map(|f| f.ty);
    write_lhs_op(b, &qualified_col, filter.op, &filter.value, ty, cast)
}

/// `<lhs> <op> <value>` for any op, `lhs` being written SQL whose binds are
/// already in. The one writer behind a plain filter and a relation span.
fn write_lhs_op(
    b: &mut Sql<'_>,
    qualified_col: &str,
    op: Op,
    value: &SqlValue,
    ty: Option<FieldType>,
    cast: Option<BindCast>,
) -> Result<(), SqlError> {
    match op {
        Op::Eq => simple_op(b, &qualified_col, " = ", value.clone(), cast),
        Op::SameInstant => {
            if matches!(value, SqlValue::DateTime(_)) && b.d.kind() == DialectKind::Sqlite {
                // The exact text, or a non-canonical spelling of the same millisecond.
                let (fmt, glob) = (sql::SQLITE_DATETIME_FORMAT, sql::SQLITE_CANONICAL_GLOB);
                b.sql.push('(');
                simple_op(b, &qualified_col, " = ", value.clone(), cast);
                b.sql.push_str(&format!(
                    " OR ({qualified_col} NOT GLOB '{glob}' AND strftime('{fmt}', {qualified_col}) = strftime('{fmt}', "
                ));
                b.push_param_typed(value.clone(), cast);
                b.sql.push_str(")))");
            } else {
                simple_op(b, &qualified_col, " = ", value.clone(), cast);
            }
        }
        Op::ExactEq if matches!(value, SqlValue::String(_)) => {
            // The plain `=` finds the rows by index, the exact one keeps the right ones.
            let by_index = b.d.exact_text_hides_index();
            if by_index {
                b.sql.push('(');
                simple_op(b, &qualified_col, " = ", value.clone(), cast);
                b.sql.push_str(" AND ");
            }
            let ph = b.bind_bare(value.clone());
            let eq = b.d.exact_text_eq(qualified_col, &ph);
            b.sql.push_str(&eq);
            if by_index {
                b.sql.push(')');
            }
        }
        Op::ExactEq => simple_op(b, &qualified_col, " = ", value.clone(), cast),
        Op::Ne => simple_op(b, &qualified_col, " <> ", value.clone(), cast),
        Op::Lt => simple_op(b, &qualified_col, " < ", value.clone(), cast),
        Op::Lte => simple_op(b, &qualified_col, " <= ", value.clone(), cast),
        Op::Gt => simple_op(b, &qualified_col, " > ", value.clone(), cast),
        Op::Gte => simple_op(b, &qualified_col, " >= ", value.clone(), cast),
        // The value of `LikeEscaped` came from `core::escape_like`, so
        // the ESCAPE clause is required: SQLite has no default escape
        // character. `!` is the portable escape; MySQL eats a backslash
        // as a string escape before LIKE ever sees it.
        Op::Like | Op::NotLike | Op::LikeEscaped => {
            write_like(
                b,
                &qualified_col,
                ty,
                value.clone(),
                matches!(op, Op::NotLike),
                matches!(op, Op::LikeEscaped),
            );
        }
        // `ILikeEscaped` is `ILike` with an ESCAPE clause added.
        Op::ILike | Op::NotILike | Op::ILikeEscaped => {
            require_op(
                b.d,
                if matches!(op, Op::ILikeEscaped) {
                    Op::ILike
                } else {
                    op
                },
            )?;
            let p = b.bind_bare(value.clone());
            b.d.write_ilike_typed(
                &mut b.sql,
                &qualified_col,
                ty,
                &p,
                matches!(op, Op::NotILike),
            );
            if matches!(op, Op::ILikeEscaped) {
                b.sql.push_str(LIKE_ESCAPE_CLAUSE);
            }
        }
        Op::Regex | Op::NotRegex | Op::IRegex | Op::NotIRegex => {
            // The builder already checked the pattern is a string.
            require_op(b.d, op)?;
            let p = b.bind_bare(value.clone());
            b.d.write_regex(
                &mut b.sql,
                &qualified_col,
                &p,
                matches!(op, Op::Regex | Op::NotRegex),
                matches!(op, Op::NotRegex | Op::NotIRegex),
            );
        }
        Op::TrigramSimilar | Op::TrigramWordSimilar => {
            // pg_trgm's `%` and `%>`. Postgres only.
            require_op(b.d, op)?;
            let p = b.bind_bare(value.clone());
            b.d.write_trigram_similar(
                &mut b.sql,
                &qualified_col,
                &p,
                matches!(op, Op::TrigramWordSimilar),
            )?;
        }
        Op::Search => {
            // Postgres full-text search. MySQL and SQLite tie their
            // FTS to the schema, so a bare column cannot be searched
            // and they reject this.
            require_op(b.d, op)?;
            let p = b.bind_bare(value.clone());
            b.d.write_search(&mut b.sql, &qualified_col, &p)?;
        }
        Op::ArrayContains | Op::ArrayContainedBy | Op::ArrayOverlap => {
            // Postgres array operators `@>`, `<@` and `&&`. The value
            // must be `SqlValue::Array`, which binds as one array
            // parameter; a `List` would expand to separate
            // placeholders, which is the wrong shape here.
            if !matches!(value, SqlValue::Array(_)) {
                return Err(SqlError::ArrayOpRequiresArray);
            }
            require_op(b.d, op)?;
            // An empty one says no element type, so it takes the column's.
            let cast = untyped_cast(b, ty.filter(|t| matches!(t, FieldType::Array(_))));
            let p = b.bind_typed(value.clone(), cast);
            let op_str: &'static str = match op {
                Op::ArrayContains => "@>",
                Op::ArrayContainedBy => "<@",
                Op::ArrayOverlap => "&&",
                _ => unreachable!(),
            };
            b.d.write_array_op(&mut b.sql, &qualified_col, &p, op_str)?;
        }
        Op::RangeContains
        | Op::RangeContainedBy
        | Op::RangeOverlap
        | Op::RangeStrictlyLeft
        | Op::RangeStrictlyRight
        | Op::RangeAdjacent => {
            // Postgres range operators. The value is either a
            // `RangeLiteral`, comparing range to range, or a scalar,
            // asking whether the range contains that element. Both
            // emit `<col> <op> <placeholder>`.
            require_op(b.d, op)?;
            // A range literal binds as text, and PG will not resolve
            // `int4range @> text`, so cast it to the column's range
            // type. A scalar must stay uncast: that is the
            // element-containment form.
            let cast = untyped_cast(b, ty.filter(|t| matches!(t, FieldType::Range(_))));
            let p = b.bind_typed(value.clone(), cast);
            let op_str: &'static str = match op {
                Op::RangeContains => "@>",
                Op::RangeContainedBy => "<@",
                Op::RangeOverlap => "&&",
                Op::RangeStrictlyLeft => "<<",
                Op::RangeStrictlyRight => ">>",
                Op::RangeAdjacent => "-|-",
                _ => unreachable!(),
            };
            b.d.write_range_op(&mut b.sql, &qualified_col, &p, op_str)?;
        }
        Op::In | Op::NotIn => {
            let SqlValue::List(elements) = value else {
                return Err(SqlError::InRequiresList);
            };
            if elements.is_empty() {
                write_empty_in(b, op);
            } else {
                b.sql.push_str(&qualified_col);
                write_in_list(b, op, elements, cast, ty);
            }
        }
        Op::Between | Op::NotBetween => {
            let SqlValue::List(bounds) = value else {
                return Err(SqlError::BetweenRequiresTwoElementList);
            };
            if bounds.len() != 2 {
                return Err(SqlError::BetweenRequiresTwoElementList);
            }
            b.sql.push_str(&qualified_col);
            b.sql.push_str(if matches!(op, Op::NotBetween) {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            });
            b.push_param_typed(bounds[0].clone(), cast);
            b.sql.push_str(" AND ");
            b.push_param_typed(bounds[1].clone(), cast);
        }
        Op::IsNull => {
            let SqlValue::Bool(is_null) = *value else {
                return Err(SqlError::IsNullRequiresBool);
            };
            b.sql.push_str(&qualified_col);
            b.sql
                .push_str(if is_null { " IS NULL" } else { " IS NOT NULL" });
        }
        Op::IsDistinctFrom | Op::IsNotDistinctFrom => {
            require_op(b.d, op)?;
            let p = b.bind_typed(value.clone(), cast);
            b.d.write_null_safe_eq(
                &mut b.sql,
                &qualified_col,
                &p,
                matches!(op, Op::IsDistinctFrom),
            );
        }
        Op::JsonContains => {
            require_op(b.d, op)?;
            let SqlValue::Json(json) = value else {
                return Err(SqlError::JsonOpRequiresJson);
            };
            let (d, mut out) = (b.d, String::new());
            d.write_json_contains(&mut out, qualified_col, json, &mut |v| b.bind_bare(v));
            b.sql.push_str(&out);
        }
        Op::JsonContainedBy => {
            require_op(b.d, op)?;
            let SqlValue::Json(_) = value else {
                return Err(SqlError::JsonOpRequiresJson);
            };
            let p = b.bind_bare(value.clone());
            b.d.write_json_contained_by(&mut b.sql, &qualified_col, &p);
        }
        Op::JsonHasKey => {
            require_op(b.d, op)?;
            let SqlValue::String(_) = value else {
                return Err(SqlError::JsonKeyRequiresString);
            };
            let p = b.bind_bare(value.clone());
            b.d.write_json_has_key(&mut b.sql, &qualified_col, &p);
        }
        Op::JsonHasAnyKey | Op::JsonHasAllKeys => {
            require_op(b.d, op)?;
            let SqlValue::List(keys) = value else {
                return Err(SqlError::JsonKeysRequiresList);
            };
            // Bind one param per key, then let the dialect build the
            // predicate from the placeholders.
            let placeholders = bind_param_list(b, keys);
            if matches!(op, Op::JsonHasAnyKey) {
                b.d.write_json_has_any_keys(&mut b.sql, &qualified_col, &placeholders);
            } else {
                b.d.write_json_has_all_keys(&mut b.sql, &qualified_col, &placeholders);
            }
        }
    }
    Ok(())
}

/// `<lhs> = <json>` / `<>` written by the dialect, when it has its own
/// JSON equality ([`Dialect::write_json_eq`]). `lhs` is written SQL whose
/// binds are already in. Whether it wrote.
fn try_json_eq(b: &mut Sql<'_>, lhs: &str, op: Op, value: &SqlValue) -> bool {
    let (Op::Eq | Op::Ne, SqlValue::Json(_)) = (op, value) else {
        return false;
    };
    let binds = b.params.len();
    let p = b.bind_bare(value.clone());
    let mut out = String::new();
    if !b.d.write_json_eq(&mut out, lhs, &p, matches!(op, Op::Ne)) {
        b.params.truncate(binds);
        return false;
    }
    b.sql.push_str(&out);
    true
}

fn simple_op(
    b: &mut Sql<'_>,
    qualified_col: &str,
    kw: &str,
    value: SqlValue,
    cast: Option<BindCast>,
) {
    b.sql.push_str(qualified_col);
    b.sql.push_str(kw);
    b.push_param_typed(value, cast);
}

/// Render `[<table>.]<col>` with the dialect's quoting. Built up
/// front so an op handler can either write it as-is or wrap it, for
/// example in `LOWER(…)`, without editing the buffer afterwards.
fn render_qualified_col(b: &Sql<'_>, column: &str) -> String {
    let mut s = String::new();
    push_qualified_col(b, &mut s, column);
    s
}

/// [`render_qualified_col`] appended to `out`.
fn push_qualified_col(b: &Sql<'_>, out: &mut String, column: &str) {
    let table = b.qualify_alias(column);
    let table = table.as_deref().map(|t| named(b.columns, t));
    push_qualified(b.d, out, table, named(b.columns, column));
}

/// `[<table>.]<column>` quoted and appended to `out`.
fn push_qualified(d: &dyn Dialect, out: &mut String, table: Option<&str>, column: &str) {
    if let Some(table) = table {
        d.push_quoted_ident(out, table);
        out.push('.');
    }
    d.push_quoted_ident(out, column);
}

/// Bind each value as a param without writing to `b.sql`, and return
/// the placeholders so a per-dialect writer can place them itself.
fn bind_param_list(b: &mut Sql<'_>, values: &[SqlValue]) -> Vec<String> {
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        out.push(b.bind_bare(v.clone()));
    }
    out
}

fn require_op(d: &dyn Dialect, op: Op) -> Result<(), SqlError> {
    if d.supports_op(op) {
        Ok(())
    } else {
        Err(SqlError::OpNotSupportedInDialect {
            op: op_label(op),
            dialect: d.name(),
        })
    }
}

fn op_label(op: Op) -> &'static str {
    match op {
        Op::Eq => "=",
        Op::SameInstant => "= (instant)",
        Op::ExactEq => "= (exact)",
        Op::Ne => "<>",
        Op::Lt => "<",
        Op::Lte => "<=",
        Op::Gt => ">",
        Op::Gte => ">=",
        Op::In => "IN",
        Op::NotIn => "NOT IN",
        Op::Like => "LIKE",
        Op::NotLike => "NOT LIKE",
        Op::ILike => "ILIKE",
        Op::NotILike => "NOT ILIKE",
        Op::LikeEscaped => "LIKE ... ESCAPE",
        Op::ILikeEscaped => "ILIKE ... ESCAPE",
        Op::Between => "BETWEEN",
        Op::NotBetween => "NOT BETWEEN",
        Op::IsNull => "IS NULL",
        Op::IsDistinctFrom => "IS DISTINCT FROM",
        Op::IsNotDistinctFrom => "IS NOT DISTINCT FROM",
        Op::JsonContains => "@>",
        Op::JsonContainedBy => "<@",
        Op::JsonHasKey => "? (json)",
        Op::JsonHasAnyKey => "?| (json)",
        Op::JsonHasAllKeys => "?& (json)",
        Op::Regex => "~ (regex)",
        Op::NotRegex => "!~ (regex)",
        Op::TrigramSimilar => "% (trigram_similar)",
        Op::TrigramWordSimilar => "%> (trigram_word_similar)",
        Op::Search => "@@ (search)",
        Op::ArrayContains => "@> (array_contains)",
        Op::ArrayContainedBy => "<@ (array_contained_by)",
        Op::ArrayOverlap => "&& (array_overlap)",
        Op::RangeContains => "@> (range_contains)",
        Op::RangeContainedBy => "<@ (range_contained_by)",
        Op::RangeOverlap => "&& (range_overlap)",
        Op::RangeStrictlyLeft => "<< (range_strictly_left)",
        Op::RangeStrictlyRight => ">> (range_strictly_right)",
        Op::RangeAdjacent => "-|- (range_adjacent)",
        Op::IRegex => "~* (iregex)",
        Op::NotIRegex => "!~* (iregex)",
    }
}

// ---- ORDER BY / LIMIT / OFFSET ----

fn write_order_limit_offset(
    b: &mut Sql<'_>,
    order_by: &[OrderItem],
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<(), SqlError> {
    write_order_limit_offset_with(b, order_by, limit, offset, |b, _, item| {
        write_order_target(b, item)
    })
}

/// [`write_order_limit_offset`] with `target` writing each item's sort key,
/// given its position in `order_by`.
fn write_order_limit_offset_with(
    b: &mut Sql<'_>,
    order_by: &[OrderItem],
    limit: Option<i64>,
    offset: Option<i64>,
    target: impl Fn(&mut Sql<'_>, usize, &OrderItem) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    use crate::core::NullsOrder;
    if !order_by.is_empty() {
        b.sql.push_str(" ORDER BY ");
        let supports_nulls = b.d.supports_nulls_order();
        let mut first = true;
        for (i, item) in order_by.iter().enumerate() {
            let (desc, nulls) = match item {
                OrderItem::Column { desc, nulls, .. } => (*desc, *nulls),
                OrderItem::Expr { desc, nulls, .. } => (*desc, *nulls),
                // Random needs neither a direction nor a NULLS
                // clause: its key is per-row and never null.
                OrderItem::Random => (false, NullsOrder::Default),
            };
            // Where there is no NULLS clause, sort on
            // `<target> IS NULL` first, then on the target itself.
            if !supports_nulls && !matches!(nulls, NullsOrder::Default) {
                if !first {
                    b.sql.push_str(", ");
                }
                first = false;
                target(b, i, item)?;
                b.sql.push_str(" IS NULL");
                // NULLS FIRST puts nulls on top, so IS NULL DESC.
                match nulls {
                    NullsOrder::First => b.sql.push_str(" DESC"),
                    NullsOrder::Last => b.sql.push_str(" ASC"),
                    NullsOrder::Default => unreachable!(),
                }
            }
            if !first {
                b.sql.push_str(", ");
            }
            first = false;
            target(b, i, item)?;
            if desc {
                b.sql.push_str(" DESC");
            }
            if supports_nulls {
                match nulls {
                    NullsOrder::First => b.sql.push_str(" NULLS FIRST"),
                    NullsOrder::Last => b.sql.push_str(" NULLS LAST"),
                    NullsOrder::Default => {}
                }
            }
        }
    }
    if let Some(n) = limit {
        let _ = write!(b.sql, " LIMIT {n}");
    } else if offset.is_some() {
        // MySQL and SQLite reject `OFFSET` with no `LIMIT`, so they
        // supply a stand-in LIMIT here. PG takes the bare OFFSET.
        if let Some(clause) = b.d.offset_without_limit_clause() {
            b.sql.push_str(clause);
        }
    }
    if let Some(n) = offset {
        let _ = write!(b.sql, " OFFSET {n}");
    }
    Ok(())
}

/// Write the `<target>` half of `<target> [DESC] [NULLS …]`. The
/// MySQL nulls workaround needs it twice, once for the `IS NULL`
/// term and once for the real sort.
fn write_order_target(b: &mut Sql<'_>, item: &OrderItem) -> Result<(), SqlError> {
    match item {
        OrderItem::Column { column, .. } => {
            let qualified = render_qualified_col(b, column);
            b.sql.push_str(&qualified);
        }
        OrderItem::Expr { expr, .. } => {
            write_expr(b, expr, None)?;
        }
        // `RANDOM()` on PG and SQLite, `RAND()` on MySQL.
        OrderItem::Random => {
            b.sql.push_str(b.d.random_fn());
            b.sql.push_str("()");
        }
    }
    Ok(())
}

// ---- RETURNING ----

fn write_returning(b: &mut Sql<'_>, returning: &[&'static str]) -> Result<(), SqlError> {
    if returning.is_empty() {
        return Ok(());
    }
    if !b.d.supports_returning() {
        // Error rather than emit SQL the backend rejects. Only the
        // executor knows whether a `LAST_INSERT_ID()` fallback fits,
        // so it catches this and decides.
        return Err(SqlError::FeatureNotSupportedInDialect {
            feature: "RETURNING",
            dialect: b.d.name(),
        });
    }
    b.sql.push_str(" RETURNING ");
    let mut first = true;
    for col in returning {
        if !first {
            b.sql.push_str(", ");
        }
        first = false;
        b.write_ident(col);
    }
    Ok(())
}

/// `select` plus a correlated `__annotated_count` of each row's children,
/// so the query keeps its WHERE, joins, ORDER BY and LIMIT.
pub(crate) fn compile_select_with_child_count(
    d: &dyn Dialect,
    select: &SelectQuery,
    child: ChildCount,
) -> Result<CompiledStatement, SqlError> {
    let mut b = Sql::new(d);
    if select.compound.is_empty() {
        b.child_count = Some(child);
        write_select(&mut b, select)?;
        return b.finish();
    }
    // A set operation counts over its merged rows, or only the head would
    // carry the column.
    const PARENT: &str = "__rustango_parent";
    let merged = SelectQuery {
        compound_order_by: Vec::new(),
        compound_limit: None,
        compound_offset: None,
        lock_mode: None,
        ..select.clone()
    };
    b.sql.push_str("SELECT ");
    b.write_ident(PARENT);
    b.sql.push_str(".*");
    write_child_count(&mut b, PARENT, child)?;
    b.sql.push_str(" FROM (");
    write_select(&mut b, &merged)?;
    b.sql.push_str(") AS ");
    b.write_ident(PARENT);
    write_order_limit_offset(
        &mut b,
        &select.compound_order_by,
        select.compound_limit,
        select.compound_offset,
    )?;
    b.finish()
}

/// Where a table known only by name lives: its model's `schema = "…"`, if any.
fn schema_of_table(table: &str) -> TableSchema<'static> {
    ModelEntry::for_table(table)
        .and_then(|e| e.schema.table_schema)
        .map_or(TableSchema::Own, TableSchema::Logical)
}

/// The children a SELECT counts per row: `child_table.fk_column = parent.parent_pk`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChildCount {
    pub child_table: &'static str,
    pub fk_column: &'static str,
    pub parent_pk: &'static str,
}

/// `, (SELECT COUNT(*) FROM child AS c WHERE c.fk = parent.pk) AS
/// __annotated_count`, under the child's global scopes. The alias keeps a
/// self-referencing child apart.
fn write_child_count(b: &mut Sql<'_>, parent: &str, child: ChildCount) -> Result<(), SqlError> {
    const CHILD: &str = "__rustango_child";
    b.sql.push_str(", (SELECT COUNT(*) FROM ");
    b.write_table_in(
        schema_of_table(child.child_table),
        child.child_table,
        Some(CHILD),
    );
    b.sql.push_str(" WHERE ");
    b.write_ident(CHILD);
    b.sql.push('.');
    b.write_ident(child.fk_column);
    b.sql.push_str(" = ");
    b.write_ident(parent);
    b.sql.push('.');
    b.write_ident(child.parent_pk);
    write_rel_scopes(b, child.child_table, Some(CHILD))?;
    b.sql.push_str(") AS ");
    b.write_ident("__annotated_count");
    Ok(())
}

/// Granularity of a `.dates()` / `.datetimes()` bucket.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DateBucket {
    Date(crate::query::DateKind),
    DateTime(DateTimeKind),
}

/// `SELECT DISTINCT <bucket(column)> FROM (<select>) WHERE column IS NOT
/// NULL ORDER BY 1`, the statement behind `.dates()` / `.datetimes()`.
pub(crate) fn compile_date_buckets(
    d: &dyn Dialect,
    select: &SelectQuery,
    column: &'static str,
    bucket: DateBucket,
    descending: bool,
) -> Result<CompiledStatement, SqlError> {
    let mut b = Sql::new(d);
    b.sql.push_str("SELECT DISTINCT ");
    let col = d.quote_ident(column);
    // PG buckets a TIMESTAMPTZ in the session zone; the others store UTC.
    let pg_utc = d.kind() == DialectKind::Postgres
        && select.model.field_by_column(column).map(|f| f.ty) == Some(FieldType::DateTime);
    b.sql.push_str(&match bucket {
        DateBucket::Date(kind) if pg_utc => {
            d.date_bucket_sql(kind, &format!("({col} AT TIME ZONE 'UTC')"), 0)
        }
        DateBucket::Date(kind) => d.date_bucket_sql(kind, &col, 0),
        DateBucket::DateTime(kind) => d.datetime_bucket_sql(kind, &col, pg_utc),
    });
    b.sql.push_str(" AS ");
    b.write_ident("rs_bucket");
    b.sql.push_str(" FROM (");
    write_select(&mut b, select)?;
    b.sql.push_str(") AS ");
    b.write_ident("rs_bucket_sub");
    // A NULL value has no bucket, and the typed decode cannot take one.
    b.sql.push_str(" WHERE ");
    b.sql.push_str(&col);
    b.sql.push_str(" IS NOT NULL");
    b.sql.push_str(" ORDER BY ");
    b.write_ident("rs_bucket");
    b.sql.push_str(if descending { " DESC" } else { " ASC" });
    b.finish()
}
