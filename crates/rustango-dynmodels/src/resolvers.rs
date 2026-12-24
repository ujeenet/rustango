//! The two resolvers: tables and columns listed in code, and tables a
//! spec row declares under a required prefix. Neither serves any table.

use std::collections::BTreeMap;

use axum::http::request::Parts;

use super::{DynIdent, DynModel, DynModelError, DynModelSpec, DynResolve, DynView, ReflectOptions};
use rustango::__dynmodels::{self as seam, Cell};
use rustango::sql::Pool;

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

    /// Shape every view this resolver builds.
    #[must_use]
    pub fn view(mut self, hook: ViewHook) -> Self {
        self.hook = Some(hook);
        self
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
        let model = DynModel::reflect(&table, pool).await?;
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
}

type Servable =
    fn(&str, &serde_json::Map<String, serde_json::Value>) -> Result<bool, DynModelError>;

/// Serves tables a spec row declares; every name needs the prefix. A view is
/// served only with a key; it and a summary table take no writes.
#[derive(Clone, Debug)]
pub struct DynSpecs {
    prefix: String,
    model: &'static rustango::core::ModelSchema,
    fields: [&'static str; 3],
    gate: (&'static [&'static str], Servable),
    opts: ReflectOptions,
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
        for f in own.iter().chain(S::GATE_FIELDS) {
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
            gate: (S::GATE_FIELDS, S::servable),
            opts: ReflectOptions::default(),
            hook: None,
        })
    }

    /// Options for every table (code, not data).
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

    /// The stored spec of the table `name` and its version, for code outside a
    /// request; `None` for a name without the prefix or a table not served now.
    ///
    /// # Errors
    /// The row cannot be read, or holds no spec of this table.
    pub async fn load(
        &self,
        name: &str,
        pool: &Pool,
    ) -> Result<Option<(DynModelSpec, i64)>, DynModelError> {
        // MySQL and SQLite compare names without case.
        let prefixed = name
            .get(..self.prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(&self.prefix));
        if !prefixed || DynIdent::parse("table", name.to_owned()).is_err() {
            return Ok(None);
        }
        let [n, s, v] = self.fields;
        let field = |f| self.model.field(f).expect("checked in `new`");
        let mut cells = vec![Cell::of(field(s)), Cell::of(field(v))];
        cells.extend(self.gate.0.iter().map(|f| Cell::of(field(f))));
        let select = seam::queryset::<super::query::Unbound>(self.model)
            .filter(n, name)
            .limit(1)
            .compile()?;
        let pin = seam::TenantPin::of(pool);
        let run = pin.on(pool).expect("a pool's own pin");
        let rows = run.rows(&select, &cells).await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        if let Some(row) = row.as_object() {
            if !(self.gate.1)(name, row)? {
                return Ok(None);
            }
        }
        let bad = |why: String| DynModelError::SpecMismatch {
            column: name.to_owned(),
            why: super::SpecMismatchKind::Spec(why),
        };
        let spec = match &row[s] {
            serde_json::Value::String(text) => serde_json::from_str(text),
            other => serde_json::from_value(other.clone()),
        }
        .map_err(|e| bad(e.to_string()))?;
        let spec: DynModelSpec = spec;
        if spec.table.as_str() != name {
            return Ok(None);
        }
        let version = row[v]
            .as_i64()
            .ok_or_else(|| bad("version is no integer".into()))?;
        Ok(Some((spec, version)))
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
        let Some((spec, version)) = self.load(name, pool).await? else {
            return Ok(None);
        };
        if let Some(view) = cached.filter(|c| c.version() == version) {
            return Ok(Some(view.clone()));
        }
        let model = DynModel::from_spec(&spec, self.opts.clone(), pool).await?;
        // The rows of such a view have no address.
        if spec.is_view() && model.pk().is_none() {
            return Ok(None);
        }
        let view = DynView::new(&model, &visible(&model))?.with_version(version);
        hooked(view, self.hook).map(Some)
    }
}
