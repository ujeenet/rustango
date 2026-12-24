//! Build a [`DynModel`]: names first, then the live catalog, then one
//! interned schema per distinct shape.

use super::ident::guard_table;
use super::query::not_filterable;
use super::spec::{DynCheck, DynColumn, DynModelSpec, ReflectOptions};
use super::DynQuerySet;
use super::{DynIdent, DynModelError, SpecMismatchKind};
use std::sync::Arc;

use rustango::__dynmodels::{
    self as seam, Interner, Leak, LiveColumn, LiveTable, MappedType, Pinned, RuleText, TablePlace,
    TenantPin,
};
use rustango::core::{AdminConfig, FieldSchema, FieldType, ModelSchema, ModelScope};
use rustango::sql::{DialectKind, Pool, SqlExecutor};

/// Every runtime schema in the process; identical shapes share one.
static DYN: Interner = Interner::new("dynmodels", 16 << 20);

/// Room for one more shape of `columns` columns, asked before a table is made
/// that nobody could then read.
#[cfg(feature = "tables")]
pub(crate) fn room_for(columns: usize, pool: &Pool) -> Result<(), DynModelError> {
    // A field, its names and its default.
    let bytes = (columns + 1) * (std::mem::size_of::<FieldSchema>() + 256);
    Ok(DYN.has_room(pool, bytes)?)
}

impl From<seam::BudgetSpent> for DynModelError {
    fn from(spent: seam::BudgetSpent) -> Self {
        let bytes = spent.bytes;
        match spent.share {
            Some(share) => Self::TenantLimit { share, bytes },
            None => Self::InternLimit { bytes },
        }
    }
}

/// A model for a table known only at runtime, bound to the pool it was read from.
///
/// A table with a composite key or none is query-only: [`Self::objects`] works,
/// and a call that names one row by its key is `NoSinglePrimaryKey`.
#[derive(Clone)]
pub struct DynModel {
    pub(crate) schema: &'static ModelSchema,
    pub(super) pk: Option<&'static FieldSchema>,
    pub(super) pin: TenantPin,
    pub(super) links: Arc<Links>,
    /// Its rows are the answer of a query, so nobody writes them.
    pub(super) read_only: bool,
    /// Who knows the tables that link to it.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(super) known: Option<super::links::Known>,
}

/// What is known of its rows and those of other tables, beside the schema.
#[derive(Default)]
pub(crate) struct Links {
    /// Its rules in words; not in the schema, as their labels are typed by people.
    pub(crate) rules: Arc<[RuleText]>,
    pub(crate) relations: Vec<Relation>,
    /// The columns of each index that lets no two rows be alike, the key's too.
    pub(crate) unique: Vec<Vec<String>>,
}

/// A foreign key of one column.
pub(crate) struct Relation {
    pub(crate) column: String,
    pub(crate) to: String,
    pub(crate) key: String,
}

impl Links {
    /// A view has no table, and so none of them.
    fn of(live: Option<&LiveTable>) -> Self {
        let Some(live) = live else {
            return Self::default();
        };
        let relations = live.fks.iter().filter_map(|fk| {
            let ([column], [key]) = (&fk.columns[..], &fk.to_columns[..]) else {
                return None;
            };
            let (column, to, key) = (column.clone(), fk.to.clone(), key.clone());
            Some(Relation { column, to, key })
        });
        let unique = live.indexes.iter().filter(|i| i.unique && !i.partial);
        let mut unique: Vec<Vec<String>> = unique.map(|i| i.columns.clone()).collect();
        // SQLite keeps no index for a whole-number key.
        let key = live.columns.iter().filter(|c| c.pk > 0);
        unique.push(key.map(|c| c.name.clone()).collect());
        Self {
            rules: Arc::default(),
            relations: relations.collect(),
            unique,
        }
    }
}

impl std::fmt::Debug for DynModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynModel")
            .field("table", &self.schema.table)
            .field("pk", &self.pk.map(|f| f.column))
            .finish_non_exhaustive()
    }
}

impl DynModel {
    /// Reflect `table`'s live columns.
    ///
    /// # Errors
    /// A refused or missing table, an unsupported column type, or a catalog
    /// failure.
    pub async fn reflect(table: &DynIdent, pool: &Pool) -> Result<Self, DynModelError> {
        Self::reflect_with(table, ReflectOptions::default(), pool).await
    }

    /// [`Self::reflect`] with options.
    ///
    /// # Errors
    /// As [`Self::reflect`], and options naming unknown columns.
    pub async fn reflect_with(
        table: &DynIdent,
        opts: ReflectOptions,
        pool: &Pool,
    ) -> Result<Self, DynModelError> {
        guard_table(table)?;
        let place = TablePlace::of(table.as_str(), opts.in_schema.as_deref(), pool)?;
        let live = read(&place, table).await?;
        let shape = reflect_shape(place.kind(), &live, &opts)?;
        Self::built(&shape, &place, Links::of(Some(&live)), false)
    }

    /// The spec's columns, each checked against the live table.
    ///
    /// # Errors
    /// As [`Self::reflect_with`], [`DynModelError::SpecMismatch`],
    /// [`DynModelError::InvalidSpec`] for a validator nobody knows, and
    /// [`DynModelError::MissingRule`] for a check the live table does not have.
    pub async fn from_spec(
        spec: &DynModelSpec,
        opts: ReflectOptions,
        pool: &Pool,
    ) -> Result<Self, DynModelError> {
        guard_table(&spec.table)?;
        precheck(spec, &opts)?;
        let place = TablePlace::of(spec.table.as_str(), opts.in_schema.as_deref(), pool)?;
        let (shape, live) = Self::shape_of(spec, &opts, &place).await?;
        let model = Self::built(
            &shape,
            &place,
            Links::of(live.as_ref()),
            spec.source.is_some(),
        )?;
        model.with_rules(&spec.checks, live.as_ref())
    }

    /// What `spec` says, checked against its table, and that table; a view has none.
    async fn shape_of(
        spec: &DynModelSpec,
        opts: &ReflectOptions,
        place: &TablePlace,
    ) -> Result<(Shape, Option<LiveTable>), DynModelError> {
        if spec.is_view() {
            // No catalog keeps the types of a view as its spec does.
            let shape = view_shape(spec, opts).finish(place.kind(), spec.table.as_str(), false)?;
            return Ok((shape, None));
        }
        let live = read(place, &spec.table).await?;
        let mut shape = spec_shape(place.kind(), &live, spec, opts)?;
        if spec.source.is_some() {
            shape.columns.iter_mut().for_each(|c| c.editable = false);
        }
        Ok((shape, Some(live)))
    }

    /// [`Self::from_spec`] for the admin's pages: without the credential
    /// columns, so no page can show or write one. `links` are `(column, table
    /// it links to, that table's key)`; `logs`: every write is in the audit log.
    #[cfg(feature = "console")]
    pub(crate) async fn for_admin(
        spec: &DynModelSpec,
        opts: ReflectOptions,
        links: Vec<(String, String, String)>,
        (logs, pool): (bool, &Pool),
    ) -> Result<Self, DynModelError> {
        guard_table(&spec.table)?;
        precheck(spec, &opts)?;
        let place = TablePlace::of(spec.table.as_str(), opts.in_schema.as_deref(), pool)?;
        let (mut shape, live) = Self::shape_of(spec, &opts, &place).await?;
        shape.admin = Some(AdminShape {
            links,
            logs,
            order: answer_order(spec),
            answer: spec.source.is_some(),
        });
        let model = Self::built(
            &shape,
            &place,
            Links::of(live.as_ref()),
            spec.source.is_some(),
        )?;
        if !spec.is_view() {
            model.key()?;
        }
        model.with_rules(&spec.checks, live.as_ref())
    }

    /// The table of `spec` as other tables' links name its rows. It asks the
    /// database nothing, and does not know its own links.
    #[cfg(feature = "console")]
    pub(crate) fn as_target(
        spec: &DynModelSpec,
        opts: &ReflectOptions,
        pool: &Pool,
    ) -> Result<Self, DynModelError> {
        let place = TablePlace::of(spec.table.as_str(), opts.in_schema.as_deref(), pool)?;
        let mut shape = told_shape(spec, opts)?;
        shape.admin = Some(AdminShape::target());
        Self::built(&shape, &place, Links::default(), true)
    }

    /// The table of `spec`, which is where the one of `like` is, for the rows a
    /// delete reaches there; `admin`: as the admin sees it.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn behind_a_link(
        spec: &DynModelSpec,
        opts: &ReflectOptions,
        (like, pin): (&'static ModelSchema, &TenantPin),
        admin: bool,
    ) -> Result<&'static ModelSchema, DynModelError> {
        let mut shape = told_shape(spec, opts)?;
        shape.admin = admin.then(AdminShape::target);
        beside(&shape, like, pin)
    }

    fn built(
        shape: &Shape,
        place: &TablePlace,
        links: Links,
        read_only: bool,
    ) -> Result<Self, DynModelError> {
        // A shared schema serves reads only.
        if let Some(logical) = place.shared() {
            if shape.columns.iter().any(|c| c.editable) {
                return Err(DynModelError::SharedSchemaWrite {
                    logical: logical.to_owned(),
                });
            }
        }
        let key = serde_json::to_vec(shape).expect("a shape always serialises");
        let (schema, pin) = place.model(&DYN, &key, |leak| shape.build(leak))?;
        let pk = schema.primary_key();
        // The admin's own shape says nothing about what code asked for.
        if shape.audit.is_some() && shape.admin.is_none() {
            super::links::remember(schema, &pin);
        }
        Ok(Self {
            schema,
            pk,
            pin,
            links: Arc::new(links),
            read_only,
            #[cfg(any(feature = "admin", feature = "tenancy"))]
            known: None,
        })
    }

    /// The same, with `rules` in words, but none over a secret column: what it
    /// asks is a secret too. Only the database keeps them, so it must have each.
    fn with_rules(
        mut self,
        rules: &[DynCheck],
        live: Option<&LiveTable>,
    ) -> Result<Self, DynModelError> {
        let kept =
            |c: &&DynCheck| live.is_some_and(|t| t.checks.iter().any(|n| n == c.name.as_str()));
        if let Some(c) = rules.iter().find(|c| !kept(c)) {
            return Err(DynModelError::MissingRule {
                table: self.table().to_owned(),
                rule: c.name.to_string(),
            });
        }
        let open: Vec<&str> = self.read_fields(false).map(|f| f.column).collect();
        let told = |c: &DynCheck| {
            let mut columns: Vec<String> = Vec::new();
            for name in c.condition.columns() {
                if !columns.iter().any(|n| n == name.as_str()) {
                    columns.push(name.to_string());
                }
            }
            columns
                .iter()
                .all(|c| open.contains(&c.as_str()))
                .then(|| RuleText {
                    name: c.name.to_string(),
                    says: match c.label() {
                        Some(label) => format!("\"{label}\" ({})", c.condition),
                        None => c.condition.to_string(),
                    },
                    columns,
                })
        };
        let rules = rules.iter().filter_map(told).collect();
        if let Some(links) = Arc::get_mut(&mut self.links) {
            links.rules = rules;
        }
        Ok(self)
    }

    #[must_use]
    pub fn schema(&self) -> &'static ModelSchema {
        self.schema
    }

    #[must_use]
    pub fn table(&self) -> &'static str {
        self.schema.table
    }

    /// The primary key; `None` for a table with a composite key or none.
    #[must_use]
    pub fn pk(&self) -> Option<&'static FieldSchema> {
        self.pk
    }

    /// The key a call on one row needs.
    pub(crate) fn key(&self) -> Result<&'static FieldSchema, DynModelError> {
        self.pk.ok_or_else(|| DynModelError::NoSinglePrimaryKey {
            table: self.table().to_owned(),
        })
    }

    /// Its rows come from a query: a view, or a summary table.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Refuse a write of rows that come from a query.
    pub(crate) fn check_writable(&self) -> Result<(), DynModelError> {
        if self.read_only {
            return Err(DynModelError::ReadOnly {
                table: self.table().to_owned(),
            });
        }
        Ok(())
    }

    pub fn columns(&self) -> impl Iterator<Item = &'static FieldSchema> {
        self.schema.fields.iter()
    }

    /// A query over the table.
    #[must_use]
    pub fn objects(&self) -> DynQuerySet {
        DynQuerySet::new(self.clone())
    }

    /// The columns a read returns.
    pub(crate) fn read_fields(
        &self,
        secrets: bool,
    ) -> impl Iterator<Item = &'static FieldSchema> + '_ {
        self.columns()
            .filter(move |f| secrets || !f.is_credential())
    }

    /// `exec`, when it runs on the pool this model was read from.
    pub(crate) fn on<'c, E: SqlExecutor<'c>>(&self, exec: E) -> Result<Pinned<E>, DynModelError> {
        self.pin.on(exec).ok_or_else(|| DynModelError::WrongTarget {
            table: self.table().to_owned(),
        })
    }

    pub(crate) fn field_named(&self, name: &str) -> Result<&'static FieldSchema, DynModelError> {
        Ok(self.field_of(name)?)
    }

    pub(crate) fn field_of(&self, name: &str) -> Result<&'static FieldSchema, Refused> {
        self.schema.field(name).ok_or_else(|| Refused::Unknown {
            table: self.table().to_owned(),
            field: name.to_owned(),
        })
    }

    /// A plain comparison or order on `name` is possible.
    pub(crate) fn check_plain(&self, name: &str) -> Result<&'static FieldSchema, Refused> {
        let f = self.field_of(name)?;
        if not_filterable(self.pin.kind(), f.ty) {
            return Err(Refused::NotFilterable {
                field: name.to_owned(),
            });
        }
        Ok(f)
    }

    /// A `filter` key's field: a JSON column takes key paths and `isnull`
    /// only. `None` for a name the queryset reports itself.
    pub(crate) fn check_lookup(&self, key: &str) -> Result<Option<&'static FieldSchema>, Refused> {
        let mut segs = key.split("__");
        let head = segs.next().unwrap_or_default();
        let Ok(f) = self.field_of(head) else {
            return Ok(None);
        };
        let next = segs.next();
        let key_path = f.ty == FieldType::Json && next.is_some_and(|s| !seam::is_lookup(s));
        if !not_filterable(self.pin.kind(), f.ty) || key_path || next == Some("isnull") {
            return Ok(Some(f));
        }
        Err(Refused::NotFilterable {
            field: head.to_owned(),
        })
    }

    /// The column of a text field `search` may scan.
    pub(crate) fn text_column(&self, name: &str) -> Result<&'static FieldSchema, Refused> {
        let f = self.field_of(name)?;
        if f.ty != FieldType::String {
            return Err(Refused::NotFilterable {
                field: name.to_owned(),
            });
        }
        Ok(f)
    }

    /// The credential column `expr` names, if any; a leaf it cannot read
    /// counts as one when the table has credentials.
    pub(crate) fn credential_in(&self, expr: &rustango::core::WhereExpr) -> Option<String> {
        use rustango::core::WhereExpr as W;
        if !self.columns().any(FieldSchema::is_credential) {
            return None;
        }
        let secret = |col: &str| {
            self.columns()
                .find(|f| f.column == col && f.is_credential())
                .map(|f| f.name.to_owned())
        };
        match expr {
            W::Predicate(p) => secret(p.column),
            W::And(xs) | W::Or(xs) | W::Xor(xs) => xs.iter().find_map(|x| self.credential_in(x)),
            W::Not(x) => self.credential_in(x),
            _ => Some("where_raw".to_owned()),
        }
    }
}

/// A name a queryset builder refused, kept until `compile`.
#[derive(Debug, Clone)]
pub(crate) enum Refused {
    Unknown { table: String, field: String },
    NotFilterable { field: String },
    Credential { table: String, field: String },
    Join { table: String, why: String },
    Condition { table: String, why: String },
    Query(rustango::core::QueryError),
}

impl From<Refused> for DynModelError {
    fn from(r: Refused) -> Self {
        match r {
            Refused::Unknown { table, field } => Self::UnknownField { table, field },
            Refused::NotFilterable { field } => Self::NotFilterable { field },
            Refused::Credential { table, field } => Self::CredentialField {
                table,
                fields: vec![field],
            },
            Refused::Join { table, why } => Self::Join { table, why },
            Refused::Condition { table, why } => super::check::invalid(table, why),
            Refused::Query(e) => Self::Query(Box::new(e)),
        }
    }
}

async fn read(place: &TablePlace, table: &DynIdent) -> Result<LiveTable, DynModelError> {
    place.read().await?.ok_or_else(|| DynModelError::NotFound {
        table: table.to_string(),
    })
}

/// A model of `shape`, where the table of `like` is.
fn beside(
    shape: &Shape,
    like: &'static ModelSchema,
    pin: &TenantPin,
) -> Result<&'static ModelSchema, DynModelError> {
    let key = serde_json::to_vec(shape).expect("a shape always serialises");
    Ok(pin.model_beside(like, &shape.table, (&DYN, &key), |leak| shape.build(leak))?)
}

/// `table` with no column: enough to find rows by their links.
pub(super) fn plain(
    table: &str,
    like: &'static ModelSchema,
    pin: &TenantPin,
) -> Result<&'static ModelSchema, DynModelError> {
    let shape = Shape {
        table: table.to_owned(),
        soft_delete: None,
        columns: Vec::new(),
        audit: None,
        admin: None,
    };
    beside(&shape, like, pin)
}

/// `name` for as long as the process lives, once.
pub(super) fn lasting(name: &str) -> Result<&'static str, DynModelError> {
    let build = |leak: &mut Leak<'_>| {
        let name = leak.str(name);
        ModelSchema::new(name, name)
    };
    Ok(DYN.model(&[b"name", name.as_bytes()], build)?.table)
}

/// The shape of `spec` from its own words.
#[cfg(any(feature = "admin", feature = "tenancy"))]
fn told_shape(spec: &DynModelSpec, opts: &ReflectOptions) -> Result<Shape, DynModelError> {
    guard_table(&spec.table)?;
    precheck(spec, opts)?;
    let mut shape = view_shape(spec, opts);
    let marked = || spec.soft_delete.as_ref().map(ToString::to_string);
    shape.soft_delete = shape.soft_delete.or_else(marked);
    Ok(shape)
}

/// What the interned schema is built from: hashing it whole keys every flag.
#[derive(serde::Serialize)]
struct Shape {
    table: String,
    soft_delete: Option<String>,
    columns: Vec<Col>,
    /// The columns the audit log keeps, none for all; `None` when it is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    audit: Option<Vec<String>>,
    /// Set for the admin's own shape of the table.
    #[serde(skip_serializing_if = "Option::is_none")]
    admin: Option<AdminShape>,
}

/// What the admin's own shape of a table adds.
#[derive(Default, serde::Serialize)]
struct AdminShape {
    /// `(column, table it links to, that table's key)`.
    links: Vec<(String, String, String)>,
    /// Every write is in the audit log, whatever the options say.
    logs: bool,
    /// How the list is sorted before anyone sorts it: a column, and whether
    /// its largest value is first.
    order: Vec<(String, bool)>,
    /// Its rows come from a query.
    answer: bool,
}

impl AdminShape {
    /// Of a table that a link leads to.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    fn target() -> Self {
        Self {
            logs: true,
            ..Self::default()
        }
    }
}

/// The order of a query's answer. A view without a key has no other way to
/// give each page of its list other rows, so every column is in it then.
#[cfg(feature = "console")]
fn answer_order(spec: &DynModelSpec) -> Vec<(String, bool)> {
    let Some(query) = spec.source.as_ref().and_then(|s| s.query()) else {
        return Vec::new();
    };
    let mut out: Vec<_> = query
        .order
        .iter()
        .map(|o| (o.name.to_string(), o.desc))
        .collect();
    if spec.key().is_none() {
        for c in &spec.columns {
            let known = out.iter().any(|(name, _)| name == c.name.as_str());
            if !known && !c.is_hidden() && !super::query::no_plain_use(c.ty.field_type()) {
                out.push((c.name.to_string(), false));
            }
        }
    }
    out
}

#[derive(serde::Serialize)]
struct Col {
    column: String,
    /// `FieldType`'s `Debug` text.
    ty: String,
    #[serde(skip)]
    field_type: FieldType,
    nullable: bool,
    primary_key: bool,
    max_length: Option<u32>,
    decimal: Option<(u32, u32)>,
    choices: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    validators: Vec<&'static str>,
    default: Option<String>,
    auto: bool,
    unique: bool,
    generated: Option<String>,
    editable: bool,
    case_insensitive: bool,
    secret: Option<bool>,
}

impl Col {
    fn new(c: &LiveColumn, m: MappedType, opts: &ReflectOptions) -> Self {
        let editable = !m.read_only && c.generated.is_none() && !opts.read_only.contains(&c.name);
        Self {
            column: c.name.clone(),
            ty: format!("{:?}", m.ty),
            field_type: m.ty,
            nullable: c.nullable,
            primary_key: c.pk > 0,
            max_length: m.max_length.filter(|_| m.ty == FieldType::String),
            decimal: m.decimal.map(|d| (d.max_digits(), d.decimal_places())),
            choices: if m.ty == FieldType::String {
                m.choices
            } else {
                Vec::new()
            },
            validators: Vec::new(),
            default: c.default.clone(),
            auto: c.auto,
            unique: c.unique,
            generated: c.generated.clone(),
            editable,
            case_insensitive: m.case_insensitive,
            secret: opts.secret.get(&c.name).copied(),
        }
    }

    fn field(&self, leak: &mut Leak<'_>) -> FieldSchema {
        let column = leak.str(&self.column);
        let mut f = FieldSchema::new(column, column, self.field_type);
        f.nullable = self.nullable;
        f.primary_key = self.primary_key;
        f.max_length = self.max_length;
        f.default = self.default.as_deref().map(|d| leak.str(d));
        f.auto = self.auto;
        f.unique = self.unique;
        f.generated_as = self.generated.as_deref().map(|g| leak.str(g));
        f.choices = (!self.choices.is_empty()).then(|| {
            let pairs: Vec<(&'static str, &'static str)> = self
                .choices
                .iter()
                .map(|c| {
                    let v = leak.str(c);
                    (v, v)
                })
                .collect();
            leak.slice(pairs)
        });
        if !self.validators.is_empty() {
            f.validators = leak.slice(self.validators.clone());
        }
        f.editable = self.editable;
        f.case_insensitive = self.case_insensitive;
        f.secret = self.secret;
        f.decimal = self
            .decimal
            .map(|(p, s)| rustango::core::DecimalSpec::new(p, s));
        f
    }
}

impl Shape {
    /// Named as its table: an error a person reads names the model.
    fn build(&self, leak: &mut Leak<'_>) -> ModelSchema {
        let mut fields: Vec<FieldSchema> = self.columns.iter().map(|c| c.field(leak)).collect();
        // No admin page can show or write a column its model does not have.
        if let Some(about) = &self.admin {
            fields.retain(|f| !f.is_credential());
            for (column, to, on) in &about.links {
                if let Some(f) = fields.iter_mut().find(|f| f.column == column) {
                    f.relation = Some(rustango::core::Relation::fk(leak.str(to), leak.str(on)));
                }
            }
        }
        // Named as its table, for errors.
        let name = leak.str(&self.table);
        let mut schema = ModelSchema::new(name, name);
        schema.fields = leak.slice(fields);
        schema.soft_delete_column = self.soft_delete.as_deref().map(|s| leak.str(s));
        schema.scope = ModelScope::Tenant;
        schema.managed = false;
        schema.audit_track = self.audit.as_ref().map(|columns| {
            let columns = columns.iter().map(|c| leak.str(c)).collect();
            leak.slice(columns)
        });
        if let Some(about) = &self.admin {
            self.dress_for_admin(about, &mut schema, leak);
            if about.logs {
                schema.audit_track = Some(&[]);
            }
        }
        schema
    }

    /// What the admin's pages read beside the columns.
    fn dress_for_admin(&self, about: &AdminShape, schema: &mut ModelSchema, leak: &mut Leak<'_>) {
        let texts = || schema.fields.iter().filter(|f| f.ty == FieldType::String);
        // A row is called by its first short text; without one, by its key.
        schema.display = texts().find(|f| f.max_length.is_some()).map(|f| f.name);
        // One line for a short text: the admin's own limit is for prose.
        let lines = texts().filter(|f| f.max_length.is_some_and(|n| n <= 255));
        let lines: Vec<_> = lines
            .filter(|f| f.choices.is_none())
            .map(|f| (f.name, "text"))
            .collect();
        let mut config = AdminConfig::DEFAULT;
        config.formfield_overrides = leak.slice(lines);
        config.actions = match self.soft_delete {
            _ if about.answer => &[],
            Some(_) => &["delete_selected", "restore_selected"],
            None => &["delete_selected"],
        };
        let order = about.order.iter().map(|(c, desc)| (leak.str(c), *desc));
        let order: Vec<_> = order.collect();
        schema.default_order = leak.slice(order);
        if about.answer {
            self.filters_for_answer(schema.fields, &mut config, leak);
        }
        schema.admin = leak.slice(vec![config]).first();
    }

    /// The filters beside the list of an answer: its groups are few values.
    fn filters_for_answer(
        &self,
        fields: &'static [FieldSchema],
        config: &mut AdminConfig,
        leak: &mut Leak<'_>,
    ) {
        let short = |f: &&FieldSchema| match f.ty {
            FieldType::Bool => true,
            FieldType::String => f.max_length.is_some_and(|n| n <= 255),
            _ => false,
        };
        let few: Vec<_> = fields
            .iter()
            .filter(short)
            .map(|f| f.name)
            .take(3)
            .collect();
        config.list_filter = leak.slice(few);
        let day = |f: &&FieldSchema| matches!(f.ty, FieldType::Date | FieldType::DateTime);
        if let Some(f) = fields.iter().find(day) {
            config.date_hierarchy = f.name;
        }
    }

    /// One key column a lookup can match when `keyed`, and a writable
    /// soft-delete column.
    fn finish(self, kind: DialectKind, table: &str, keyed: bool) -> Result<Self, DynModelError> {
        let key = self.columns.iter().find(|c| c.primary_key);
        // An entry names its row by the key.
        if (keyed || self.audit.is_some()) && key.is_none() {
            return Err(DynModelError::NoSinglePrimaryKey {
                table: table.to_owned(),
            });
        }
        // A key no `WHERE` can match would let a write commit, then fail to read back.
        if let Some(key) = key.filter(|k| not_filterable(kind, k.field_type)) {
            return Err(DynModelError::SpecMismatch {
                column: key.column.clone(),
                why: SpecMismatchKind::KeyType,
            });
        }
        if let Some(sd) = &self.soft_delete {
            let c = self
                .columns
                .iter()
                .find(|c| &c.column == sd)
                .ok_or_else(|| DynModelError::UnknownField {
                    table: table.to_owned(),
                    field: sd.clone(),
                })?;
            if !(c.nullable && c.field_type == FieldType::DateTime && c.editable) {
                return Err(DynModelError::SpecMismatch {
                    column: sd.clone(),
                    why: SpecMismatchKind::SoftDelete,
                });
            }
        }
        Ok(self)
    }
}

/// `opts` may name only columns in `known`.
fn check_named<'a>(
    table: &str,
    opts: &ReflectOptions,
    known: impl Fn(&str) -> bool,
) -> Result<(), DynModelError> {
    match opts.named().find(|n| !known(n)) {
        Some(n) => Err(DynModelError::UnknownField {
            table: table.to_owned(),
            field: n.to_owned(),
        }),
        None => Ok(()),
    }
}

/// `c` read as `ty` when code says so, else as the type map reads it.
fn mapped_as(c: &LiveColumn, ty: Option<FieldType>) -> Result<MappedType, DynModelError> {
    let unsupported = || DynModelError::UnsupportedType {
        column: c.name.clone(),
        raw_type: c.raw_type.clone(),
    };
    let Some(ty) = ty else {
        return c.mapped.clone().ok_or_else(unsupported);
    };
    if !c.holds(ty) {
        return Err(DynModelError::SpecMismatch {
            column: c.name.clone(),
            why: SpecMismatchKind::Type {
                live: c.raw_type.clone(),
            },
        });
    }
    let mut m = c.mapped.clone().ok_or_else(unsupported)?;
    if m.ty != ty {
        m.ty = ty;
        m.decimal = None;
    }
    Ok(m)
}

fn reflect_shape(
    kind: DialectKind,
    live: &LiveTable,
    opts: &ReflectOptions,
) -> Result<Shape, DynModelError> {
    check_named(&live.name, opts, |n| {
        live.columns.iter().any(|c| c.name == n)
    })?;
    // Part of a composite key finds no single row: such a table is query-only.
    let keyed = live.columns.iter().filter(|c| c.pk > 0).count() == 1;
    let mut columns = Vec::with_capacity(live.columns.len());
    for c in live.columns.iter().filter(|c| !opts.skip.contains(&c.name)) {
        DynIdent::column(c.name.as_str())?;
        let m = mapped_as(c, opts.ty.get(&c.name).copied())?;
        let mut col = Col::new(c, m, opts);
        col.primary_key &= keyed;
        columns.push(col);
    }
    Shape {
        table: live.name.clone(),
        soft_delete: opts.soft_delete.clone(),
        audit: opts.audit.columns(),
        columns,
        admin: None,
    }
    .finish(kind, &live.name, keyed)
}

/// Spec checks that need no SQL: one key, no repeats, options name spec columns.
fn precheck(spec: &DynModelSpec, opts: &ReflectOptions) -> Result<(), DynModelError> {
    let table = spec.table.as_str();
    let mut seen = std::collections::BTreeSet::new();
    for c in &spec.columns {
        c.name.as_column()?;
        let checks = c.check_validators();
        checks.map_err(|why| super::check::invalid(table, why))?;
        if !seen.insert(c.name.as_str()) {
            return Err(DynModelError::SpecMismatch {
                column: c.name.to_string(),
                why: SpecMismatchKind::Duplicate,
            });
        }
    }
    let keys = spec.columns.iter().filter(|c| c.primary_key).count();
    if keys != 1 && !(spec.is_view() && keys == 0) {
        return Err(DynModelError::NoSinglePrimaryKey {
            table: table.to_owned(),
        });
    }
    check_named(table, opts, |n| seen.contains(n))
}

/// The columns of a view, as its spec has them: nothing writes them.
fn view_shape(spec: &DynModelSpec, opts: &ReflectOptions) -> Shape {
    let shown = |c: &&DynColumn| !opts.skip.contains(c.name.as_str());
    let col = |c: &DynColumn| {
        let name = c.name.to_string();
        let field_type = opts.ty.get(&name).copied().unwrap_or(c.ty.field_type());
        let hidden = c.secret.then_some(true);
        Col {
            ty: format!("{field_type:?}"),
            field_type,
            nullable: c.nullable,
            primary_key: c.primary_key,
            max_length: c.max_length,
            decimal: c.decimal.map(|d| (d.digits, d.places)),
            choices: Vec::new(),
            validators: Vec::new(),
            default: None,
            auto: false,
            unique: false,
            generated: None,
            editable: false,
            case_insensitive: false,
            secret: hidden.or_else(|| opts.secret.get(&name).copied()),
            column: name,
        }
    };
    Shape {
        table: spec.table.to_string(),
        soft_delete: opts.soft_delete.clone(),
        audit: opts.audit.columns(),
        columns: spec.columns.iter().filter(shown).map(col).collect(),
        admin: None,
    }
}

fn spec_shape(
    kind: DialectKind,
    live: &LiveTable,
    spec: &DynModelSpec,
    opts: &ReflectOptions,
) -> Result<Shape, DynModelError> {
    let live_pks = live.columns.iter().filter(|c| c.pk > 0).count();
    let mut columns = Vec::with_capacity(spec.columns.len());
    for sc in spec
        .columns
        .iter()
        .filter(|c| !opts.skip.contains(c.name.as_str()))
    {
        let mismatch = |why| DynModelError::SpecMismatch {
            column: sc.name.to_string(),
            why,
        };
        let c = live
            .columns
            .iter()
            .find(|c| c.name == sc.name.as_str())
            .ok_or_else(|| mismatch(SpecMismatchKind::Missing))?;
        let ty = opts.ty.get(&c.name).copied().unwrap_or(sc.ty.field_type());
        let m = mapped_as(c, Some(ty))?;
        if c.nullable != sc.nullable {
            return Err(mismatch(SpecMismatchKind::Nullable { live: c.nullable }));
        }
        let mut col = Col::new(c, m, opts);
        if sc.primary_key {
            let live_key = c.pk == 1 && live_pks == 1;
            if !(live_key || (col.unique && !c.nullable)) {
                return Err(mismatch(SpecMismatchKind::PrimaryKey));
            }
            col.primary_key = true;
            col.unique = false;
        } else {
            col.primary_key = false;
            // Only the spec's key is generated server-side for inserts.
            col.auto = false;
        }
        if let Some(n) = sc.max_length {
            match col.max_length {
                Some(live) if n > live => {
                    return Err(mismatch(SpecMismatchKind::MaxLength { live }))
                }
                _ => col.max_length = Some(n).filter(|_| ty == FieldType::String),
            }
        }
        if ty == FieldType::String && !sc.choices.is_empty() {
            col.choices.clone_from(&sc.choices);
        }
        if ty == FieldType::String {
            let known = sc.validators.iter().map(|n| seam::named_validator(n, None));
            col.validators = known.filter_map(|k| Some(k.ok()?.0)).collect();
        }
        col.editable &= spec.touched.as_ref() != Some(&sc.name);
        // Add-only: data may hide a column, only code may un-hide one.
        if sc.secret {
            col.secret = Some(true);
        }
        columns.push(col);
    }
    let marked = || spec.soft_delete.as_ref().map(ToString::to_string);
    Shape {
        table: live.name.clone(),
        soft_delete: opts.soft_delete.clone().or_else(marked),
        audit: opts.audit.columns(),
        columns,
        admin: None,
    }
    .finish(kind, &live.name, true)
}

/// A model over a derived schema, for parity tests.
#[cfg(all(test, feature = "sqlite"))]
pub(super) fn over(schema: &'static ModelSchema, pool: &Pool) -> DynModel {
    DynModel {
        schema,
        pk: schema.primary_key(),
        pin: TenantPin::of(pool),
        links: Arc::default(),
        read_only: false,
        #[cfg(any(feature = "admin", feature = "tenancy"))]
        known: None,
    }
}

#[cfg(all(test, feature = "sqlite"))]
pub(super) fn interner() -> &'static Interner {
    &DYN
}
