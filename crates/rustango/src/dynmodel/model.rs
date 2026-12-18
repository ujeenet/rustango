//! Build a [`DynModel`]: names first, then the live catalog, then one
//! interned schema per distinct shape.

use super::ident::guard_table;
use super::spec::{DynModelSpec, ReflectOptions};
use super::{DynIdent, DynModelError, SpecMismatchKind};
use crate::core::intern::{InternError, Interner, Leak};
use crate::core::{
    FieldSchema, FieldSchemaParts, FieldType, ModelSchema, ModelSchemaParts, ModelScope,
};
use std::sync::Arc;

use crate::migrate::v2::catalog::{read_table, LiveColumn, LiveTable};
use crate::migrate::v2::render::TableRef;
use crate::sql::SchemaAliasError;
use crate::migrate::v2::typemap::{compatible, Mapped};
use super::query::not_filterable;
use super::DynQuerySet;
use crate::sql::{DialectKind, Pool, PoolRef, SqlExecutor};

/// Every runtime schema in the process; identical shapes share one.
static DYN: Interner = Interner::new("dyn_models", 16 << 20);

/// A model for a table known only at runtime, bound to the pool it was read from.
#[derive(Clone)]
pub struct DynModel {
    pub(super) schema: &'static ModelSchema,
    pub(super) pk: &'static FieldSchema,
    pub(super) target: PoolRef,
    pub(super) kind: DialectKind,
    /// A schema-mode tenant's schema; its statements always name it.
    pub(super) own: Option<Arc<str>>,
}

impl std::fmt::Debug for DynModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynModel")
            .field("table", &self.schema.table)
            .field("pk", &self.pk.column)
            .finish_non_exhaustive()
    }
}

impl DynModel {
    /// Reflect `table`'s live columns.
    ///
    /// # Errors
    /// A refused or missing table, an unsupported column type, no single
    /// primary key, or a catalog failure.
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
        let place = Place::of(table, &opts, pool)?;
        let live = place.read(pool).await?;
        let shape = reflect_shape(pool.dialect().kind(), &live, &opts)?;
        Self::interned(place.finish(shape)?, pool, place.own)
    }

    /// The spec's columns, each checked against the live table.
    ///
    /// # Errors
    /// As [`Self::reflect_with`], and [`DynModelError::SpecMismatch`].
    pub async fn from_spec(
        spec: &DynModelSpec,
        opts: ReflectOptions,
        pool: &Pool,
    ) -> Result<Self, DynModelError> {
        guard_table(&spec.table)?;
        precheck(spec, &opts)?;
        let place = Place::of(&spec.table, &opts, pool)?;
        let live = place.read(pool).await?;
        let shape = spec_shape(pool.dialect().kind(), &live, spec, &opts)?;
        Self::interned(place.finish(shape)?, pool, place.own)
    }

    fn interned(
        shape: Shape,
        pool: &Pool,
        own: Option<Arc<str>>,
    ) -> Result<Self, DynModelError> {
        let json = serde_json::to_vec(&shape).expect("a shape always serialises");
        let key = crate::core::intern::key(&[b"dyn", &json]);
        let schema = DYN.get_or_build(key, |leak| Ok::<_, ()>(shape.build(&key, leak)));
        let schema = match schema {
            Ok(s) => s,
            Err(InternError::Full(full)) => {
                return Err(DynModelError::InternLimit { bytes: full.cap })
            }
            Err(InternError::Build(())) => unreachable!("a shape always builds"),
        };
        let pk = schema
            .fields
            .iter()
            .find(|f| f.primary_key)
            .expect("a shape has one key");
        Ok(Self {
            schema,
            pk,
            target: PoolRef::of(pool),
            kind: pool.dialect().kind(),
            own,
        })
    }

    /// Run `fut`, a statement of this model, in its tenant schema.
    pub(crate) async fn scoped<F: std::future::Future>(&self, fut: F) -> F::Output {
        crate::sql::schema_alias::in_tenant_schema(self.own.clone(), fut).await
    }

    #[must_use]
    pub fn schema(&self) -> &'static ModelSchema {
        self.schema
    }

    #[must_use]
    pub fn table(&self) -> &'static str {
        self.schema.table
    }

    #[must_use]
    pub fn pk(&self) -> &'static FieldSchema {
        self.pk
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
        self.columns().filter(move |f| secrets || !f.is_credential())
    }

    /// `exec` runs on the pool this model was read from.
    pub(crate) fn check_target<'c, E: SqlExecutor<'c>>(
        &self,
        exec: &E,
    ) -> Result<(), DynModelError> {
        if exec.pool_addr() == Some(self.target.addr()) {
            Ok(())
        } else {
            Err(DynModelError::WrongTarget {
                table: self.table().to_owned(),
            })
        }
    }

    #[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
    pub(crate) fn field_named(&self, name: &str) -> Result<&'static FieldSchema, DynModelError> {
        Ok(self.field_of(name)?)
    }

    fn field_of(&self, name: &str) -> Result<&'static FieldSchema, Refused> {
        self.schema.field(name).ok_or_else(|| Refused::Unknown {
            table: self.table().to_owned(),
            field: name.to_owned(),
        })
    }

    /// A plain comparison or order on `name` is possible.
    pub(crate) fn check_plain(&self, name: &str) -> Result<&'static FieldSchema, Refused> {
        let f = self.field_of(name)?;
        if not_filterable(self.kind, f.ty) {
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
        let key_path = f.ty == FieldType::Json
            && next.is_some_and(|s| !crate::query::is_lookup_suffix(s));
        if !not_filterable(self.kind, f.ty) || key_path || next == Some("isnull") {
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
    pub(crate) fn credential_in(&self, expr: &crate::core::WhereExpr) -> Option<String> {
        use crate::core::WhereExpr as W;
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
        }
    }
}

/// Where the table is read, and how its statements name the schema.
struct Place {
    at: TableRef,
    table_schema: Option<String>,
    own: Option<Arc<str>>,
}

impl Place {
    /// An alias from code, else a schema-mode tenant's schema from the
    /// pool's tag, else the connection's own. No SQL.
    fn of(table: &DynIdent, opts: &ReflectOptions, pool: &Pool) -> Result<Self, DynModelError> {
        use crate::sql::schema_alias;
        let table = table.to_string();
        if let Some(logical) = &opts.in_schema {
            if pool.dialect().kind() == DialectKind::Sqlite {
                return Err(SchemaAliasError::Unsupported {
                    logical: logical.clone(),
                    reason: schema_alias::SQLITE_UNSUPPORTED,
                }
                .into());
            }
            let physical = schema_alias::for_pool(pool).physical(logical)?.to_owned();
            return Ok(Self {
                at: TableRef {
                    table,
                    schema: Some(physical),
                },
                table_schema: Some(logical.clone()),
                own: None,
            });
        }
        let own = crate::sql::tenant_schema_of(pool);
        Ok(Self {
            at: TableRef {
                table,
                schema: own.clone(),
            },
            table_schema: own
                .is_some()
                .then(|| schema_alias::TENANT_SCHEMA_MARK.to_owned()),
            own: own.map(Arc::from),
        })
    }

    async fn read(&self, pool: &Pool) -> Result<LiveTable, DynModelError> {
        read_table(pool, self.at.clone())
            .await?
            .ok_or_else(|| DynModelError::NotFound {
                table: self.at.table.clone(),
            })
    }

    /// A shared alias entry serves reads only: every column must be read-only.
    fn finish(&self, mut shape: Shape) -> Result<Shape, DynModelError> {
        if let Some(logical) = self.table_schema.as_deref().filter(|_| self.own.is_none()) {
            let shared = crate::sql::schema_alias::refuse_shared_write(logical).is_err();
            if shared && shape.columns.iter().any(|c| c.editable) {
                return Err(DynModelError::SharedSchemaWrite {
                    logical: logical.to_owned(),
                });
            }
        }
        shape.table_schema = self.table_schema.clone();
        Ok(shape)
    }
}

/// What the interned schema is built from: hashing it whole keys every flag.
#[derive(serde::Serialize)]
struct Shape {
    table: String,
    table_schema: Option<String>,
    soft_delete: Option<String>,
    columns: Vec<Col>,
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
    default: Option<String>,
    auto: bool,
    unique: bool,
    generated: Option<String>,
    editable: bool,
    case_insensitive: bool,
    secret: Option<bool>,
}

impl Col {
    fn new(live: &LiveTable, c: &LiveColumn, m: Mapped, opts: &ReflectOptions) -> Self {
        let unique = c.pk == 0
            && live.indexes.iter().any(|ix| {
                ix.unique && ix.valid && ix.predicate.is_none() && ix.columns == [c.name.as_str()]
            });
        let editable =
            m.read_only.is_none() && c.generated.is_none() && !opts.read_only.contains(&c.name);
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
            default: c.default.clone(),
            auto: c.auto,
            unique,
            generated: c.generated.as_ref().map(|g| g.expr.clone()),
            editable,
            case_insensitive: m.case_insensitive,
            secret: opts.secret.get(&c.name).copied(),
        }
    }

    fn field(&self, leak: &mut Leak) -> FieldSchema {
        let column = leak.str(&self.column);
        let choices = (!self.choices.is_empty()).then(|| {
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
        FieldSchema::from_parts(FieldSchemaParts {
            name: column,
            column,
            ty: self.field_type,
            nullable: self.nullable,
            primary_key: self.primary_key,
            relation: None,
            max_length: self.max_length,
            min: None,
            max: None,
            default: self.default.as_deref().map(|d| leak.str(d)),
            auto: self.auto,
            auto_now: false,
            unique: self.unique,
            generated_as: self.generated.as_deref().map(|g| leak.str(g)),
            help_text: None,
            choices,
            db_comment: None,
            verbose_name: None,
            editable: self.editable,
            blank: false,
            case_insensitive: self.case_insensitive,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: self.secret,
            decimal: self
                .decimal
                .map(|(p, s)| crate::core::DecimalSpec::new(p, s)),
        })
    }
}

impl Shape {
    fn build(&self, key: &[u8; 32], leak: &mut Leak) -> ModelSchema {
        let fields: Vec<FieldSchema> = self.columns.iter().map(|c| c.field(leak)).collect();
        let name = format!("__dyn:{}@{}", self.table, crate::hex::hex_encode(&key[..6]));
        ModelSchema::from_parts(ModelSchemaParts {
            name: leak.str(&name),
            table: leak.str(&self.table),
            table_schema: self.table_schema.as_deref().map(|s| leak.str(s)),
            fields: leak.fields(fields),
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: self.soft_delete.as_deref().map(|s| leak.str(s)),
            permissions: false,
            audit_track: None,
            m2m: &[],
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: false,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        })
    }

    /// One key column a lookup can match, and a writable soft-delete column.
    fn finish(self, kind: DialectKind, table: &str) -> Result<Self, DynModelError> {
        let mut keys = self.columns.iter().filter(|c| c.primary_key);
        let (Some(key), None) = (keys.next(), keys.next()) else {
            return Err(DynModelError::NoSinglePrimaryKey {
                table: table.to_owned(),
            });
        };
        // A key no `WHERE` can match would let a write commit, then fail to read back.
        if super::query::not_filterable(kind, key.field_type) {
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
fn mapped_as(
    kind: DialectKind,
    c: &LiveColumn,
    ty: Option<FieldType>,
) -> Result<Mapped, DynModelError> {
    let unsupported = || DynModelError::UnsupportedType {
        column: c.name.clone(),
        raw_type: c.raw_type.clone(),
    };
    let Some(ty) = ty else {
        return c.mapped(kind).ok_or_else(unsupported);
    };
    if !compatible(kind, &c.raw_type, &c.facts, ty) {
        return Err(DynModelError::SpecMismatch {
            column: c.name.clone(),
            why: SpecMismatchKind::Type {
                live: c.raw_type.clone(),
            },
        });
    }
    let mut m = c.mapped(kind).ok_or_else(unsupported)?;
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
    if live.columns.iter().filter(|c| c.pk > 0).count() != 1 {
        return Err(DynModelError::NoSinglePrimaryKey {
            table: live.name.clone(),
        });
    }
    let mut columns = Vec::with_capacity(live.columns.len());
    for c in live.columns.iter().filter(|c| !opts.skip.contains(&c.name)) {
        DynIdent::parse("column", c.name.clone())?;
        let m = mapped_as(kind, c, opts.ty.get(&c.name).copied())?;
        columns.push(Col::new(live, c, m, opts));
    }
    Shape {
        table: live.name.clone(),
        table_schema: None,
        soft_delete: opts.soft_delete.clone(),
        columns,
    }
    .finish(kind, &live.name)
}

/// Spec checks that need no SQL: one key, no repeats, options name spec columns.
fn precheck(spec: &DynModelSpec, opts: &ReflectOptions) -> Result<(), DynModelError> {
    let table = spec.table.as_str();
    let mut seen = std::collections::BTreeSet::new();
    for c in &spec.columns {
        if !seen.insert(c.name.as_str()) {
            return Err(DynModelError::SpecMismatch {
                column: c.name.to_string(),
                why: SpecMismatchKind::Duplicate,
            });
        }
    }
    if spec.columns.iter().filter(|c| c.primary_key).count() != 1 {
        return Err(DynModelError::NoSinglePrimaryKey {
            table: table.to_owned(),
        });
    }
    check_named(table, opts, |n| seen.contains(n))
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
        let m = mapped_as(kind, c, Some(ty))?;
        if c.nullable != sc.nullable {
            return Err(mismatch(SpecMismatchKind::Nullable { live: c.nullable }));
        }
        let mut col = Col::new(live, c, m, opts);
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
        // Add-only: data may hide a column, only code may un-hide one.
        if sc.secret {
            col.secret = Some(true);
        }
        columns.push(col);
    }
    Shape {
        table: live.name.clone(),
        table_schema: None,
        soft_delete: opts.soft_delete.clone(),
        columns,
    }
    .finish(kind, &live.name)
}

/// A model over a derived schema, for parity tests.
#[cfg(all(test, feature = "sqlite"))]
pub(super) fn over(schema: &'static ModelSchema, pool: &Pool) -> DynModel {
    DynModel {
        schema,
        pk: schema.primary_key().expect("a key"),
        target: PoolRef::of(pool),
        kind: pool.dialect().kind(),
        own: None,
    }
}

#[cfg(all(test, feature = "sqlite"))]
pub(super) fn interner() -> &'static Interner {
    &DYN
}
