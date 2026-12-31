//! What a delete takes or changes through the links to its table. The core
//! follows those of registered models; these are in the database only.

use std::collections::{BTreeMap, HashMap};
#[cfg(any(feature = "admin", feature = "tenancy"))]
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};

use super::model::{lasting, plain};
use super::{DynModel, DynModelError};
#[cfg(any(feature = "admin", feature = "tenancy"))]
use super::{DynSpecs, DynTables};
use rustango::__dynmodels::{Below, RowLinks, TenantPin};
use rustango::core::ModelSchema;
use rustango::sql::PoolTx;

/// A table and its schema.
type Place = (String, Option<&'static str>);
type Audited = HashMap<Place, Vec<(TenantPin, &'static ModelSchema)>>;

/// The audited models code read in this process, by table and pool: a delete
/// that reaches one writes its entries too.
static AUDITED: Mutex<Option<Audited>> = Mutex::new(None);

/// Remember `schema`, which has the audit on.
pub(crate) fn remember(schema: &'static ModelSchema, pin: &TenantPin) {
    let mut all = AUDITED.lock().unwrap_or_else(PoisonError::into_inner);
    let here = all
        .get_or_insert_default()
        .entry((schema.table.to_owned(), schema.table_schema));
    let here = here.or_default();
    here.retain(|(p, _)| !p.is_closed() && !p.same(pin));
    here.push((pin.clone(), schema));
}

fn remembered(at: Place, pin: &TenantPin) -> Option<&'static ModelSchema> {
    let all = AUDITED.lock().unwrap_or_else(PoisonError::into_inner);
    let mut here = all.as_ref()?.get(&at)?.iter();
    here.find(|(p, _)| p.same(pin)).map(|(_, s)| *s)
}

fn any_remembered(pin: &TenantPin) -> bool {
    let all = AUDITED.lock().unwrap_or_else(PoisonError::into_inner);
    let mut models = all.iter().flat_map(HashMap::values).flatten();
    models.any(|(p, _)| p.same(pin))
}

/// Who made a model, and so knows the other tables.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[derive(Clone)]
pub(crate) enum Known {
    Specs(Arc<DynSpecs>),
    Tables(Arc<DynTables>),
}

/// The models of some tables, by name.
pub(crate) type Models = BTreeMap<String, &'static ModelSchema>;

/// `below` with a model for each table: of `known`, or one code audits, or
/// one with nothing but the name.
pub(crate) fn joined(
    below: Below,
    (like, pin): (&'static ModelSchema, &TenantPin),
    known: &Models,
) -> Result<RowLinks, DynModelError> {
    let audited = |m: &&'static ModelSchema| m.audit_track.is_some();
    let model_of = |table: &str| {
        if table == like.table {
            return Ok(like);
        }
        let known = known.get(table).copied();
        let logs = known.filter(audited);
        let logs = logs.or_else(|| remembered((table.to_owned(), like.table_schema), pin));
        match logs.or(known) {
            Some(model) => Ok(model),
            None => plain(table, like, pin),
        }
    };
    below.with_models(model_of, lasting)
}

impl DynModel {
    /// A delete of its rows may have to write an entry for a row, here or
    /// behind a link.
    pub(crate) fn may_log(&self) -> bool {
        #[cfg(any(feature = "admin", feature = "tenancy"))]
        let told = match &self.known {
            Some(Known::Specs(s)) => s.audits(),
            Some(Known::Tables(t)) => t.audits(),
            None => false,
        };
        #[cfg(not(any(feature = "admin", feature = "tenancy")))]
        let told = false;
        self.schema.audit_track.is_some() || told || any_remembered(&self.pin)
    }

    /// The links a delete of its rows follows, read in `tx`.
    pub(crate) async fn row_links(&self, tx: &mut PoolTx<'_>) -> Result<RowLinks, DynModelError> {
        let below = self.on(&mut *tx)?.links(self.schema).await?;
        let below = below.below(self.table());
        #[cfg(any(feature = "admin", feature = "tenancy"))]
        let known = match &self.known {
            Some(Known::Specs(s)) => {
                s.models_of(&below.tables(), self, self.on(&mut *tx)?)
                    .await?
            }
            _ => Models::new(),
        };
        #[cfg(not(any(feature = "admin", feature = "tenancy")))]
        let known = Models::new();
        joined(below, (self.schema, &self.pin), &known)
    }
}

#[cfg(any(feature = "admin", feature = "tenancy"))]
mod web {
    use std::future::Future;
    use std::pin::Pin;

    use super::{joined, Known, Models};
    use crate::{DynIdent, DynModel, DynModelError, ReflectOptions};
    use rustango::__dynmodels::{alias_of, app_judges_rows, FindLinks, LinksError, RowLinks};
    use rustango::sql::Pool;

    impl DynModel {
        /// [`Self::row_links`] outside a transaction, so it can also read the
        /// columns of a table that no spec describes.
        async fn links_on(&self, pool: &Pool) -> Result<RowLinks, DynModelError> {
            let below = self.on(pool)?.links(self.schema).await?;
            let below = below.below(self.table());
            let tables = below.tables();
            let mut known = match &self.known {
                Some(Known::Specs(s)) => s.models_of(&tables, self, self.on(pool)?).await?,
                Some(Known::Tables(t)) => t.models_of(&tables, pool).await?,
                None => Models::new(),
            };
            // The app's rules for single rows need the row.
            let any = ["view", "add", "change", "delete"];
            for table in tables {
                let judged = app_judges_rows(table, &any);
                if table == self.table() || known.contains_key(table) || !judged {
                    continue;
                }
                let mut opts = ReflectOptions::default();
                opts.in_schema = alias_of(self.schema).map(str::to_owned);
                let name = DynIdent::parse("table", table.to_owned())?;
                let model = Self::reflect_with(&name, opts, pool).await?;
                known.insert(table.to_owned(), model.schema);
            }
            joined(below, (self.schema, &self.pin), &known)
        }
    }

    impl FindLinks for DynModel {
        fn links<'a>(
            &'a self,
            pool: &'a Pool,
        ) -> Pin<Box<dyn Future<Output = Result<RowLinks, String>> + Send + 'a>> {
            Box::pin(async move { self.links_on(pool).await.map_err(|e| e.to_string()) })
        }

        fn links_or_why<'a>(
            &'a self,
            pool: &'a Pool,
        ) -> Pin<Box<dyn Future<Output = Result<RowLinks, LinksError>> + Send + 'a>> {
            Box::pin(async move {
                self.links_on(pool).await.map_err(|e| match e {
                    DynModelError::Exec(e) => LinksError::Database(*e),
                    e => LinksError::Logged(e.to_string()),
                })
            })
        }
    }
}
