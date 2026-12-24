//! The two resolvers: tables and columns listed in code, and tables a
//! spec row declares under a required prefix. Neither serves any table.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::http::request::Parts;

use super::hidden::Hidden;
use super::links::{Known, Models};
use super::query::Unbound;
use super::{
    DynIdent, DynModel, DynModelError, DynModelSpec, DynResolve, DynSource, DynView, ReflectOptions,
};
use rustango::__dynmodels::{self as seam, Cell};
use rustango::sql::{Pool, SqlExecutor};

/// Shapes each view before it is served: permissions, filters, owner.
pub type ViewHook = fn(DynView) -> Result<DynView, DynModelError>;

/// Which columns a listed table serves.
#[derive(Clone, Debug)]
enum Columns {
    Listed(Vec<String>),
    /// Every column but credentials, new ones included.
    All,
}

/// Serves only the tables, and columns, named here.
#[derive(Clone, Debug)]
pub struct DynTables {
    tables: BTreeMap<String, Columns>,
    opts: ReflectOptions,
    hook: Option<ViewHook>,
}

impl DynTables {
    /// `(table, columns)` pairs; a column added later is not served.
    ///
    /// # Errors
    /// [`DynModelError::InvalidName`] for a name that is no identifier.
    pub fn allow(tables: &[(&str, &[&str])]) -> Result<Self, DynModelError> {
        let mut out = Self {
            tables: BTreeMap::new(),
            opts: ReflectOptions::default(),
            hook: None,
        };
        for (table, cols) in tables {
            DynIdent::parse("table", (*table).to_owned())?;
            for c in *cols {
                DynIdent::column(*c)?;
            }
            let cols = cols.iter().map(|&c| c.to_owned()).collect();
            out.tables
                .insert((*table).to_owned(), Columns::Listed(cols));
        }
        Ok(out)
    }

    /// Serve every non-credential column of these tables, new ones too.
    ///
    /// # Errors
    /// [`DynModelError::InvalidName`].
    pub fn all_columns(mut self, tables: &[&str]) -> Result<Self, DynModelError> {
        for table in tables {
            DynIdent::parse("table", (*table).to_owned())?;
            self.tables.insert((*table).to_owned(), Columns::All);
        }
        Ok(self)
    }

    /// Options for every table here, so a column they name must be in each.
    #[must_use]
    pub fn options(mut self, opts: ReflectOptions) -> Self {
        self.opts = opts;
        self
    }

    /// Shape every view this resolver builds.
    #[must_use]
    pub fn view(mut self, hook: ViewHook) -> Self {
        self.hook = Some(hook);
        self
    }

    pub(crate) fn audits(&self) -> bool {
        self.opts.audit.columns().is_some()
    }

    /// The models of those of `names` that are listed here.
    pub(crate) async fn models_of(
        &self,
        names: &[&str],
        pool: &Pool,
    ) -> Result<Models, DynModelError> {
        let mut out = Models::new();
        for name in names.iter().filter(|n| self.tables.contains_key(**n)) {
            let table = DynIdent::parse("table", (*name).to_owned())?;
            let model = DynModel::reflect_with(&table, self.opts.clone(), pool).await?;
            out.insert((*name).to_owned(), model.schema());
        }
        Ok(out)
    }
}

/// Every non-credential column of `model`.
fn visible(model: &DynModel) -> Vec<&'static str> {
    model
        .columns()
        .filter(|f| !f.is_credential())
        .map(|f| f.name)
        .collect()
}

fn hooked(view: DynView, hook: Option<ViewHook>) -> Result<DynView, DynModelError> {
    match hook {
        Some(h) => h(view),
        None => Ok(view),
    }
}

#[async_trait::async_trait]
impl DynResolve for DynTables {
    async fn resolve(
        &self,
        name: &str,
        _req: &Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError> {
        let Some(cols) = self.tables.get(name) else {
            return Ok(None);
        };
        if let Some(view) = cached {
            return Ok(Some(view.clone()));
        }
        let table = DynIdent::parse("table", name.to_owned())?;
        let mut model = DynModel::reflect_with(&table, self.opts.clone(), pool).await?;
        model.known = Some(Known::Tables(Arc::new(self.clone())));
        let view = match cols {
            Columns::Listed(c) => {
                let c: Vec<&str> = c.iter().map(String::as_str).collect();
                DynView::new(&model, &c)?
            }
            Columns::All => DynView::new(&model, &visible(&model))?,
        };
        hooked(view, self.hook).map(Some)
    }
}

/// A model whose rows hold table specs: the table name, the spec as JSON
/// (a JSON column or JSON text) and a version bumped on every change.
pub trait DynSpecSource: rustango::core::Model {
    const NAME_FIELD: &'static str = "name";
    const SPEC_FIELD: &'static str = "spec";
    const VERSION_FIELD: &'static str = "version";
    /// A text field with the name people read, for the admin's pages. `None`
    /// or an empty text: the table's name without its prefix.
    const LABEL_FIELD: Option<&'static str> = None;

    /// More fields [`Self::servable`] reads, as JSON.
    const GATE_FIELDS: &'static [&'static str] = &[];

    /// Whether the row of `name` is served; asked before its spec is read.
    ///
    /// # Errors
    /// The row cannot be served now, such as one of an unknown format.
    fn servable(
        _name: &str,
        _row: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<bool, DynModelError> {
        Ok(true)
    }

    /// Whether the table of this row is being changed now. Its old shape is
    /// served while the table has it, else the answer is a 503.
    fn changing(_row: &serde_json::Map<String, serde_json::Value>) -> bool {
        false
    }
}

type RowOf = serde_json::Map<String, serde_json::Value>;

/// What a [`DynSpecSource`] reads of a row before its spec.
#[derive(Clone, Copy, Debug)]
struct Gate {
    fields: &'static [&'static str],
    servable: fn(&str, &RowOf) -> Result<bool, DynModelError>,
    changing: fn(&RowOf) -> bool,
}

/// Serves tables a spec row declares; every name needs the prefix. A view is
/// served only with a key; it and a summary table take no writes.
#[derive(Clone, Debug)]
pub struct DynSpecs {
    prefix: String,
    model: &'static rustango::core::ModelSchema,
    fields: [&'static str; 3],
    label: Option<&'static str>,
    gate: Gate,
    opts: ReflectOptions,
    /// A table may lack a column the options name.
    #[cfg(feature = "console")]
    lenient: bool,
    hook: Option<ViewHook>,
}

impl DynSpecs {
    /// Specs from `S`'s rows, for tables named `prefix…`.
    ///
    /// # Errors
    /// [`DynModelError::InvalidName`] for an empty or non-identifier prefix,
    /// [`DynModelError::UnknownField`] when `S` lacks a named field.
    pub fn new<S: DynSpecSource>(prefix: &str) -> Result<Self, DynModelError> {
        if prefix.is_empty() {
            return Err(DynModelError::InvalidName {
                what: "prefix",
                name: String::new(),
            });
        }
        DynIdent::parse("prefix", prefix.to_owned())?;
        let own = [S::NAME_FIELD, S::SPEC_FIELD, S::VERSION_FIELD];
        let more = S::GATE_FIELDS.iter().copied().chain(S::LABEL_FIELD);
        for f in own.into_iter().chain(more) {
            if S::SCHEMA.field(f).is_none() {
                return Err(DynModelError::UnknownField {
                    table: S::SCHEMA.table.to_owned(),
                    field: (*f).to_owned(),
                });
            }
        }
        Ok(Self {
            prefix: prefix.to_owned(),
            model: S::SCHEMA,
            fields: own,
            label: S::LABEL_FIELD,
            gate: Gate {
                fields: S::GATE_FIELDS,
                servable: S::servable,
                changing: S::changing,
            },
            opts: ReflectOptions::default(),
            #[cfg(feature = "console")]
            lenient: false,
            hook: None,
        })
    }

    /// Options for every table (code, not data). A view and a summary table
    /// take those for columns they have; which rows they show, their query says.
    #[must_use]
    pub fn options(mut self, opts: ReflectOptions) -> Self {
        self.opts = opts;
        self
    }

    /// Shape every view this resolver builds.
    #[must_use]
    pub fn view(mut self, hook: ViewHook) -> Self {
        self.hook = Some(hook);
        self
    }

    /// `fields` of the spec rows `query` finds.
    async fn rows(
        &self,
        query: rustango::query::QuerySet<Unbound>,
        fields: impl IntoIterator<Item = &'static str>,
        pool: &Pool,
    ) -> Result<Vec<serde_json::Value>, DynModelError> {
        let pin = seam::TenantPin::of(pool);
        self.rows_on(query, fields, pin.on(pool).expect("a pool's own pin"))
            .await
    }

    async fn rows_on<'c, E: SqlExecutor<'c>>(
        &self,
        query: rustango::query::QuerySet<Unbound>,
        fields: impl IntoIterator<Item = &'static str>,
        run: seam::Pinned<E>,
    ) -> Result<Vec<serde_json::Value>, DynModelError> {
        let field = |f| self.model.field(f).expect("checked in `new`");
        let cells: Vec<_> = fields.into_iter().map(|f| Cell::of(field(f))).collect();
        Ok(run.rows(&query.compile()?, &cells).await?)
    }

    pub(crate) fn audits(&self) -> bool {
        self.opts.audit.columns().is_some()
    }

    /// The models of those of `names` that a spec describes, for the rows a
    /// delete of `parent` rows reaches; from their specs alone.
    pub(crate) async fn models_of<'c, E: SqlExecutor<'c>>(
        &self,
        names: &[&str],
        parent: &DynModel,
        run: seam::Pinned<E>,
    ) -> Result<Models, DynModelError> {
        let at = (parent.schema, &parent.pin);
        self.behind_links(names, at, run, false).await
    }

    async fn behind_links<'c, E: SqlExecutor<'c>>(
        &self,
        names: &[&str],
        at: (&'static rustango::core::ModelSchema, &seam::TenantPin),
        run: seam::Pinned<E>,
        admin: bool,
    ) -> Result<Models, DynModelError> {
        let mut out = Models::new();
        for row in self.rows_of(names, run).await? {
            let model = DynModel::behind_a_link(&row.spec, &self.options_of(&row.spec), at, admin)?;
            out.insert(row.spec.table.to_string(), model);
        }
        Ok(out)
    }

    /// `name` starts with the prefix, in any case, and is an identifier.
    fn may_name(&self, name: &str) -> bool {
        let prefix = name.get(..self.prefix.len());
        prefix.is_some_and(|p| p.eq_ignore_ascii_case(&self.prefix))
            && DynIdent::parse("table", name.to_owned()).is_ok()
    }

    /// The stored spec of the table `name` and its version, for code outside a
    /// request; `None` for a name without the prefix or a dropped table. While
    /// the table is being changed it is the old one: a model of it that does not
    /// fit any more is [`DynModelError::table_changed`].
    ///
    /// # Errors
    /// The row cannot be read, or holds no spec of this table.
    pub async fn load(
        &self,
        name: &str,
        pool: &Pool,
    ) -> Result<Option<(DynModelSpec, i64)>, DynModelError> {
        let row = self.row(name, pool).await?;
        Ok(row.map(|r| (r.spec, r.version)))
    }

    /// What this resolver serves for the table `name`, with its options and its
    /// hook; `None` as for a request. It asks for no permission.
    ///
    /// # Errors
    /// As [`Self::load`], and the hook's own.
    pub async fn served(&self, name: &str, pool: &Pool) -> Result<Option<DynView>, DynModelError> {
        match self.row(name, pool).await? {
            Some(row) => self.view_of(&row, pool).await,
            None => Ok(None),
        }
    }

    /// `e`, met while `row` was served: busy when the table changed under it.
    async fn explain(&self, row: &SpecRow, e: DynModelError, pool: &Pool) -> DynModelError {
        if !(e.table_changed() || e.is_unknown_table()) {
            return e;
        }
        let table = row.spec.table.as_str();
        match self.changed(table, row.version, pool).await {
            Ok(true) => DynModelError::Busy {
                table: table.to_owned(),
            },
            _ => e,
        }
    }

    /// The table `name` is being changed, or is no longer the one of `version`.
    async fn changed(&self, name: &str, version: i64, pool: &Pool) -> Result<bool, DynModelError> {
        let now = self.row(name, pool).await?;
        Ok(now.is_none_or(|r| r.changing || r.version != version))
    }

    /// The options that fit `spec`.
    fn options_of(&self, spec: &DynModelSpec) -> ReflectOptions {
        match spec.source {
            Some(_) => self.opts.clone().for_answer(spec),
            #[cfg(feature = "console")]
            None if self.lenient => self.opts.clone().fitting(spec),
            None => self.opts.clone(),
        }
    }

    /// What the options hide behind the question of `spec`. It costs a query for
    /// each step from an answer to the answers it reads.
    pub(crate) async fn hidden(
        &self,
        spec: &DynModelSpec,
        pool: &Pool,
    ) -> Result<Hidden<'_>, DynModelError> {
        let mut known = vec![spec.clone()];
        let mut at = 0;
        while self.opts.hide_any() && at < known.len() {
            let read = known[at..].iter().filter_map(|s| s.source.as_ref());
            let read = read.flat_map(DynSource::tables);
            let read: BTreeSet<_> = read.map(ToString::to_string).collect();
            let is_new = |t: &&str| !known.iter().any(|s| s.table.as_str() == *t);
            let read: Vec<&str> = read.iter().map(String::as_str).filter(is_new).collect();
            at = known.len();
            let run = seam::TenantPin::of(pool).on(pool);
            let more = self.rows_of(&read, run.expect("a pool's own pin")).await?;
            known.extend(more.into_iter().map(|r| r.spec));
        }
        Ok(Hidden::new(&self.opts, &known))
    }

    /// `spec` as it is served: an answer without what came from a hidden
    /// column. `None` for a view with nothing left to show.
    async fn shown(
        &self,
        spec: &DynModelSpec,
        pool: &Pool,
    ) -> Result<Option<DynModelSpec>, DynModelError> {
        if spec.source.is_none() {
            return Ok(Some(spec.clone()));
        }
        let shown = self.hidden(spec, pool).await?.mark(spec.clone());
        let any = shown.columns.iter().any(|c| !c.is_hidden());
        Ok(Some(shown).filter(|_| any))
    }

    async fn view_of(&self, row: &SpecRow, pool: &Pool) -> Result<Option<DynView>, DynModelError> {
        let Some(spec) = &self.shown(&row.spec, pool).await? else {
            return Ok(None);
        };
        let mut model = match DynModel::from_spec(spec, self.options_of(spec), pool).await {
            Ok(model) => model,
            Err(e) => return Err(self.explain(row, e, pool).await),
        };
        model.known = Some(Known::Specs(Arc::new(self.clone())));
        // The rows of such a view have no address.
        if spec.is_view() && model.pk().is_none() {
            return Ok(None);
        }
        let view = DynView::new(&model, &visible(&model))?.with_version(row.version);
        hooked(view, self.hook).map(Some)
    }

    /// The served row of the table `name`; `None` too for a row of another spelling.
    async fn row(&self, name: &str, pool: &Pool) -> Result<Option<SpecRow>, DynModelError> {
        if !self.may_name(name) {
            return Ok(None);
        }
        let [n, ..] = self.fields;
        let select = seam::queryset::<Unbound>(self.model)
            .filter(n, name)
            .limit(1);
        let rows = self.rows(select, self.row_fields(), pool).await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        self.read_row(name, &row)
    }

    /// The served rows of `names`, in one query; one that cannot be read is
    /// left out.
    async fn rows_of<'c, E: SqlExecutor<'c>>(
        &self,
        names: &[&str],
        run: seam::Pinned<E>,
    ) -> Result<Vec<SpecRow>, DynModelError> {
        use rustango::core::{Op, SqlValue};
        let names: Vec<&str> = names.iter().copied().filter(|n| self.may_name(n)).collect();
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let [n, ..] = self.fields;
        let list = names.iter().map(|n| SqlValue::from((*n).to_owned()));
        let list = SqlValue::List(list.collect());
        let select = seam::queryset::<Unbound>(self.model).filter_op(n, Op::In, list);
        let rows = self.rows_on(select, self.row_fields(), run).await?;
        let read = |row: &serde_json::Value| {
            let name = row[n].as_str().filter(|name| names.contains(name))?;
            self.read_row(name, row).ok()?
        };
        Ok(rows.iter().filter_map(read).collect())
    }

    /// What [`Self::read_row`] reads.
    fn row_fields(&self) -> impl Iterator<Item = &'static str> {
        let gate = self.gate.fields.iter().copied();
        self.fields.into_iter().chain(gate).chain(self.label)
    }

    /// `row` as the spec row of the table `name`.
    fn read_row(
        &self,
        name: &str,
        row: &serde_json::Value,
    ) -> Result<Option<SpecRow>, DynModelError> {
        let [_, s, v] = self.fields;
        let mut changing = false;
        if let Some(row) = row.as_object() {
            if !(self.gate.servable)(name, row)? {
                return Ok(None);
            }
            changing = (self.gate.changing)(row);
        }
        let bad = |why: String| DynModelError::SpecMismatch {
            column: name.to_owned(),
            why: super::SpecMismatchKind::Spec(why),
        };
        let spec: DynModelSpec = match &row[s] {
            serde_json::Value::String(text) => serde_json::from_str(text),
            other => serde_json::from_value(other.clone()),
        }
        .map_err(|e| bad(e.to_string()))?;
        let version = row[v]
            .as_i64()
            .ok_or_else(|| bad("version is no integer".into()))?;
        if spec.table.as_str() != name {
            return Ok(None);
        }
        let label = self.label.and_then(|l| row[l].as_str());
        Ok(Some(SpecRow {
            label: label.unwrap_or_default().to_owned(),
            spec,
            version,
            changing,
        }))
    }
}

/// One spec row.
struct SpecRow {
    spec: DynModelSpec,
    version: i64,
    changing: bool,
    /// Empty when the row names none.
    #[cfg_attr(not(feature = "console"), allow(dead_code))]
    label: String,
}

/// One table for the admin's pages.
#[cfg(feature = "console")]
pub(crate) struct ForAdmin {
    pub(crate) model: DynModel,
    pub(crate) label: String,
    pub(crate) linked: Vec<&'static rustango::core::ModelSchema>,
}

/// `e` without the name of a hidden column of `spec`: a person reads it.
#[cfg(feature = "console")]
fn without_secrets(spec: &DynModelSpec, e: DynModelError) -> DynModelError {
    match e {
        DynModelError::SpecMismatch { column, why }
            if spec
                .column(&column)
                .is_some_and(super::DynColumn::is_hidden) =>
        {
            let column = String::new();
            DynModelError::SpecMismatch { column, why }
        }
        e => e,
    }
}

/// What the admin's pages read.
#[cfg(feature = "console")]
impl DynSpecs {
    /// Options for tables that people make: each table takes those for the
    /// columns it has.
    #[must_use]
    pub(crate) fn lenient(mut self, opts: ReflectOptions) -> Self {
        self.opts = opts;
        self.lenient = true;
        self
    }

    pub(crate) fn opts(&self) -> &ReflectOptions {
        &self.opts
    }

    /// The model whose rows are the specs.
    pub(crate) fn lister(&self) -> &'static rustango::core::ModelSchema {
        self.model
    }

    /// The table `name` for the admin, as its spec row and the table are now,
    /// with the tables it links to that `linked` wants. `logs`: every write is
    /// in the audit log, else as the options say.
    pub(crate) async fn for_admin(
        &self,
        name: &str,
        linked: &(dyn Fn(&str) -> bool + Send + Sync),
        (logs, pool): (bool, &Pool),
    ) -> Result<Option<ForAdmin>, DynModelError> {
        let Some(row) = self.row(name, pool).await? else {
            return Ok(None);
        };
        let Some(spec) = self.shown(&row.spec, pool).await? else {
            return Ok(None);
        };
        let mut others: Vec<&str> = row.spec.targets().filter(|to| *to != name).collect();
        others.sort_unstable();
        others.dedup();
        let run = seam::TenantPin::of(pool).on(pool);
        let others = self
            .rows_of(&others, run.expect("a pool's own pin"))
            .await?;
        // A link names the key it stores, which only the target's spec tells.
        let key = |to: &str| {
            let mut all = std::iter::once(&row).chain(&others);
            let of = all.find(|r| r.spec.table.as_str() == to)?;
            Some(of.spec.key()?.name.to_string())
        };
        let links = row.spec.columns.iter().filter_map(|c| {
            let to = c.references.as_ref()?.table.as_str();
            Some((c.name.to_string(), to.to_owned(), key(to)?))
        });
        let links = links.collect();
        let opts = self.options_of(&spec);
        let model = DynModel::for_admin(&spec, opts, links, (logs, pool)).await;
        let model = match model {
            Ok(model) => model,
            Err(e) => match self.explain(&row, e, pool).await {
                e if e.is_unknown_table() => return Ok(None),
                e => return Err(without_secrets(&Hidden::new(&self.opts, &[]).mark(spec), e)),
            },
        };
        let mut targets = Vec::new();
        for r in others.iter().filter(|r| !r.changing) {
            if r.spec.source.is_some() || !linked(r.spec.table.as_str()) {
                continue;
            }
            match DynModel::as_target(&r.spec, &self.options_of(&r.spec), pool) {
                Ok(target) => targets.push(target.schema()),
                Err(e) => {
                    let table = r.spec.table.as_str();
                    tracing::warn!(target: "rustango::dynmodels", error = %e, table, "link target");
                }
            }
        }
        Ok(Some(ForAdmin {
            model,
            label: self.label_of(name, &row.label),
            linked: targets,
        }))
    }

    /// The links a delete of `table` rows follows in the admin, where every
    /// change is in the audit log.
    pub(crate) async fn admin_links(
        &self,
        table: &'static rustango::core::ModelSchema,
        pool: &Pool,
    ) -> Result<seam::RowLinks, DynModelError> {
        let pin = seam::TenantPin::of(pool);
        let run = || pin.on(pool).expect("a pool's own pin");
        let below = run().links(table).await?.below(table.table);
        let tables = below.tables();
        let known = self.behind_links(&tables, (table, &pin), run(), true);
        let known = known.await?;
        super::links::joined(below, (table, &pin), &known)
    }

    /// `ud_spare_parts` with the prefix `ud_`: "Spare parts".
    pub(crate) fn caption(&self, name: &str) -> String {
        let words = name[self.prefix.len()..].replace('_', " ");
        let words = words.trim();
        let mut chars = words.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().chain(chars).collect(),
            None => name.to_owned(),
        }
    }

    fn label_of(&self, name: &str, label: &str) -> String {
        match label.trim() {
            "" => self.caption(name),
            label => label.to_owned(),
        }
    }

    /// Every served table and its name for people, sorted by the first; a row
    /// that cannot be served is left out.
    pub(crate) async fn labels(&self, pool: &Pool) -> Result<Vec<(String, String)>, DynModelError> {
        let [n, ..] = self.fields;
        let all = seam::queryset::<Unbound>(self.model).order_by(&[(n, false)]);
        let gate = self.gate.fields.iter().copied();
        let fields = std::iter::once(n).chain(gate).chain(self.label);
        let rows = self.rows(all, fields, pool).await?;
        let served = |r: &serde_json::Value| {
            let name = r[n].as_str().filter(|n| self.may_name(n))?;
            let ok = matches!((self.gate.servable)(name, r.as_object()?), Ok(true));
            let label = self.label.and_then(|l| r[l].as_str()).unwrap_or_default();
            ok.then(|| (name.to_owned(), self.label_of(name, label)))
        };
        Ok(rows.iter().filter_map(served).collect())
    }
}

#[async_trait::async_trait]
impl DynResolve for DynSpecs {
    async fn resolve(
        &self,
        name: &str,
        _req: &Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError> {
        let Some(row) = self.row(name, pool).await? else {
            return Ok(None);
        };
        if let Some(view) = cached.filter(|c| c.version() == row.version) {
            return Ok(Some(view.clone()));
        }
        self.view_of(&row, pool).await
    }

    async fn changed_since(&self, view: &DynView, pool: &Pool) -> bool {
        let table = view.model().table();
        let changed = self.changed(table, view.version(), pool).await;
        changed.unwrap_or(false)
    }
}
