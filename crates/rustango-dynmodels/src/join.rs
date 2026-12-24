//! Reads that follow a foreign key: the joined model, its fixed name in the
//! query, and the columns it adds to a row.

use rustango::__dynmodels::Interner;
use rustango::core::joins::{aliased, joined_label};
use rustango::core::{
    Expr, FieldSchema, Filter, Join, JoinKind, ModelSchema, Op, SqlValue, WhereExpr,
};

use super::model::Refused;
use super::DynModel;

/// Names of joined columns, as `customer.city`. They come from tables' own
/// columns, so there are few.
static JOINED: Interner = Interner::new("dynmodels joins", 4 << 20);

/// More than a person can read, and each costs the database.
const MAX_JOINS: usize = 5;
/// The names in the SQL, which no caller chooses.
const ALIASES: [&str; MAX_JOINS] = ["j1", "j2", "j3", "j4", "j5"];

/// One followed relation.
#[derive(Clone)]
pub(crate) struct Joined {
    /// What its columns are called by: `customer`, or `customer.region`.
    pub(crate) name: String,
    alias: &'static str,
    pub(crate) model: DynModel,
    kind: JoinKind,
    /// The column of the relation: its table's name in the query, and its own.
    from: (&'static str, &'static str),
    key: &'static str,
    /// The model's fields, in order, as they come back in a row; the comment
    /// of each is its name in the select list.
    labels: &'static ModelSchema,
}

/// Where a name in a query points.
#[derive(Clone, Copy)]
pub(crate) enum Place<'q> {
    Own(&'static FieldSchema),
    Joined(&'q Joined, &'static FieldSchema),
}

impl Place<'_> {
    pub(crate) fn field(&self) -> &'static FieldSchema {
        match self {
            Self::Own(f) | Self::Joined(_, f) => f,
        }
    }

    pub(crate) fn expr(&self) -> Expr {
        match self {
            Self::Own(f) => Expr::Column(f.column),
            Self::Joined(j, f) => aliased(j.alias, f.column),
        }
    }
}

impl Joined {
    /// Follow `path`, a relation column of `base` or of a join before, to `model`.
    pub(crate) fn follow(
        base: &DynModel,
        before: &[Self],
        path: &str,
        model: &DynModel,
        kind: JoinKind,
    ) -> Result<Self, Refused> {
        let refuse = |why: String| Refused::Join {
            table: base.table().to_owned(),
            why,
        };
        let Some(alias) = ALIASES.get(before.len()) else {
            return Err(refuse(format!("a query joins at most {MAX_JOINS} tables")));
        };
        let (parent, column) = match path.rsplit_once('.') {
            None => (None, path),
            Some((name, column)) => (
                Some(find(before, name).ok_or_else(|| unjoined(base, name))?),
                column,
            ),
        };
        let (source, table) = match parent {
            None => (base, base.table()),
            Some(j) => (&j.model, j.alias),
        };
        let field = source.field_of(column)?;
        let to = model.table();
        let relation = source.links.relations.iter().find(|r| r.column == column);
        let relation = relation
            .filter(|r| r.to == to)
            .ok_or_else(|| refuse(format!("`{path}` does not point to `{to}`")))?;
        if !base.pin.same(&model.pin) {
            return Err(refuse(format!("`{to}` was read from another pool")));
        }
        let key = model.field_of(&relation.key)?.column;
        // `customer_id` is called `customer`, unless a column has that name.
        let short = column.strip_suffix("_id").filter(|s| !s.is_empty());
        let short = short.filter(|s| source.schema.field(s).is_none());
        let name = match parent {
            None => short.unwrap_or(column).to_owned(),
            Some(j) => format!("{}.{}", j.name, short.unwrap_or(column)),
        };
        if find(before, &name).is_some() {
            return Err(refuse(format!("`{path}` is joined twice")));
        }
        let shape = model.schema.name.as_bytes();
        let key_parts = [alias.as_bytes(), name.as_bytes(), shape];
        let labels = JOINED.model(&key_parts, |leak| {
            let mut fields = Vec::with_capacity(model.schema.fields.len());
            for f in model.schema.fields {
                let mut out = FieldSchema::new(
                    leak.str(&format!("{name}.{}", f.name)),
                    leak.str(joined_label(alias, f.column).as_str()),
                    f.ty,
                );
                out.decimal = f.decimal;
                out.nullable = true;
                out.db_comment = Some(leak.str(&format!("{alias}.{}", f.column)));
                fields.push(out);
            }
            let mut schema = ModelSchema::new("__dyn_joined", "__dyn_joined");
            schema.fields = leak.slice(fields);
            schema
        });
        let labels = labels.map_err(|full| Refused::InternLimit { bytes: full.bytes })?;
        Ok(Self {
            name,
            alias,
            model: model.clone(),
            kind,
            from: (table, field.column),
            key,
            labels,
        })
    }

    /// The join as the ORM takes it. A deleted row counts as not there.
    pub(crate) fn sql(&self) -> Join {
        let (table, column) = self.from;
        let mut on = vec![WhereExpr::ExprCompare {
            lhs: aliased(self.alias, self.key),
            op: Op::Eq,
            rhs: aliased(table, column),
        }];
        if let Some(deleted) = self.model.schema.soft_delete_column {
            on.push(Filter::new(deleted, Op::IsNull, SqlValue::Bool(true)).into());
        }
        Join::new(self.model.schema, self.alias, self.kind, WhereExpr::And(on))
    }

    /// `field` as it comes back, and its name in the select list.
    pub(crate) fn output(&self, field: &FieldSchema) -> (&'static FieldSchema, &'static str) {
        let mut own = self.model.schema.fields.iter().zip(self.labels.fields);
        let found = own.find(|(f, _)| f.column == field.column);
        let (_, label) = found.expect("made from the same fields");
        (label, label.db_comment.expect("set with it"))
    }

    /// `test`, over this model's columns, in the joined query. `None` for a
    /// lookup that only a query of the model itself can write.
    pub(crate) fn lift(&self, test: WhereExpr) -> Option<WhereExpr> {
        let all = |xs: Vec<WhereExpr>| -> Option<Vec<WhereExpr>> {
            xs.into_iter().map(|x| self.lift(x)).collect()
        };
        Some(match test {
            WhereExpr::Predicate(f) => WhereExpr::ExprCompare {
                lhs: aliased(self.alias, f.column),
                op: f.op,
                rhs: Expr::Literal(f.value),
            },
            WhereExpr::And(xs) => WhereExpr::And(all(xs)?),
            WhereExpr::Or(xs) => WhereExpr::Or(all(xs)?),
            WhereExpr::Not(x) => WhereExpr::Not(Box::new(self.lift(*x)?)),
            _ => return None,
        })
    }

    /// `test` is false, or there is no joined row it could be true for.
    pub(crate) fn lift_not(&self, test: WhereExpr) -> Option<WhereExpr> {
        let test = self.lift(test)?;
        if self.kind != JoinKind::Left {
            return Some(test);
        }
        Some(WhereExpr::Or(vec![
            test,
            WhereExpr::ExprCompare {
                lhs: aliased(self.alias, self.key),
                op: Op::IsNull,
                rhs: Expr::Literal(SqlValue::Bool(true)),
            },
        ]))
    }
}

pub(crate) fn find<'q>(joins: &'q [Joined], name: &str) -> Option<&'q Joined> {
    joins.iter().find(|j| j.name == name)
}

pub(crate) fn unjoined(base: &DynModel, name: &str) -> Refused {
    Refused::Join {
        table: base.table().to_owned(),
        why: format!("nothing is joined as `{name}`"),
    }
}

/// `name` in a query of `base`: its own column, or `customer.city`.
pub(crate) fn place<'q>(
    base: &DynModel,
    joins: &'q [Joined],
    name: &str,
) -> Result<Place<'q>, Refused> {
    let Some((join, column)) = name.rsplit_once('.') else {
        return Ok(Place::Own(base.field_of(name)?));
    };
    let j = find(joins, join).ok_or_else(|| unjoined(base, join))?;
    Ok(Place::Joined(j, j.model.field_of(column)?))
}
